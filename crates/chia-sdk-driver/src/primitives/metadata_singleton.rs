use chia_protocol::{Bytes32, Coin};
use chia_puzzle_types::{
    EveProof, Proof,
    nft::NftStateLayerSolution,
    offer::{NotarizedPayment, SettlementPaymentsSolution},
    singleton::SingletonSolution,
};
use chia_puzzles::NFT_OWNERSHIP_LAYER_HASH;
use chia_sdk_types::{Condition, Conditions, conditions::CreateCoin};
use clvm_traits::{ClvmDecoder, FromClvm, MatchByte};
use clvm_utils::{ToTreeHash, TreeHash};
use clvmr::{Allocator, NodePtr};

use crate::{
    CostBudget, DriverError, HashedPtr, Launcher, Layer, NftStateLayer, Puzzle, SettlementLayer,
    Singleton, SingletonInfo, SingletonLayer, Spend, SpendContext, SpendWithConditions,
    run_metadata_updater_with_budget, run_new_metadata_update,
};

/// The layers of a [`MetadataSingleton`]: a [`SingletonLayer`] and an [`NftStateLayer`], around the
/// p2 puzzle `I`.
pub type MetadataSingletonLayers<I> = SingletonLayer<NftStateLayer<HashedPtr, I>>;

/// Information needed to construct the outer puzzle of a [`MetadataSingleton`].
/// It does not include the p2 puzzle, which must be stored separately.
///
/// This describes any singleton whose only layer is the [`NftStateLayer`], with no
/// [`NftOwnershipLayer`](crate::NftOwnershipLayer). The reference wallet trades two kinds of these
/// in offers:
///
/// - NFT0 (v0) NFTs, which have no owner and no royalties.
/// - Data layer stores, whose metadata is `(root . ())` and whose metadata updater is the puzzle
///   `11`, which returns its solution as the new metadata.
///
/// The reference wallet's data layer offers can be parsed, but not taken by making their requested
/// payments: those are placeholders (a payment of 1 to the zero puzzle hash, with a zero nonce),
/// and the maker's spends only become valid once the taker fills in proofs of inclusion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MetadataSingletonInfo {
    /// The coin id of the launcher coin that created the singleton.
    pub launcher_id: Bytes32,
    /// The metadata stored in the [`NftStateLayer`].
    pub metadata: HashedPtr,
    /// The tree hash of the metadata updater puzzle, which is the only way to change the metadata.
    pub metadata_updater_puzzle_hash: Bytes32,
    /// The hash of the p2 puzzle inside of the [`NftStateLayer`].
    pub p2_puzzle_hash: Bytes32,
}

impl MetadataSingletonInfo {
    /// Creates a new [`MetadataSingletonInfo`] from its fields.
    pub fn new(
        launcher_id: Bytes32,
        metadata: HashedPtr,
        metadata_updater_puzzle_hash: Bytes32,
        p2_puzzle_hash: Bytes32,
    ) -> Self {
        Self {
            launcher_id,
            metadata,
            metadata_updater_puzzle_hash,
            p2_puzzle_hash,
        }
    }

    /// Parses a [`MetadataSingletonInfo`] from a [`Puzzle`], returning it along with its p2 puzzle.
    ///
    /// Returns [`None`] if the puzzle isn't a singleton with an [`NftStateLayer`], or if the layer
    /// inside it is an [`NftOwnershipLayer`](crate::NftOwnershipLayer), since that's an NFT (see
    /// [`NftInfo::parse`](crate::NftInfo::parse)).
    pub fn parse(
        allocator: &Allocator,
        puzzle: Puzzle,
    ) -> Result<Option<(Self, Puzzle)>, DriverError> {
        let Some(layers) = MetadataSingletonLayers::<Puzzle>::parse_puzzle(allocator, puzzle)?
        else {
            return Ok(None);
        };

        let p2_puzzle = layers.inner_puzzle.inner_puzzle;

        if p2_puzzle
            .as_curried()
            .is_some_and(|curried| curried.mod_hash == NFT_OWNERSHIP_LAYER_HASH.into())
        {
            return Ok(None);
        }

        Ok(Some((Self::from_layers(&layers), p2_puzzle)))
    }

    /// Extracts the [`MetadataSingletonInfo`] from parsed [`MetadataSingletonLayers`], hashing the
    /// p2 puzzle.
    pub fn from_layers<I>(layers: &MetadataSingletonLayers<I>) -> Self
    where
        I: ToTreeHash,
    {
        Self {
            launcher_id: layers.launcher_id,
            metadata: layers.inner_puzzle.metadata,
            metadata_updater_puzzle_hash: layers.inner_puzzle.metadata_updater_puzzle_hash,
            p2_puzzle_hash: layers.inner_puzzle.inner_puzzle.tree_hash().into(),
        }
    }

    /// Constructs the [`MetadataSingletonLayers`] for this singleton around the given p2 puzzle.
    #[must_use]
    pub fn into_layers<I>(self, p2_puzzle: I) -> MetadataSingletonLayers<I> {
        SingletonLayer::new(
            self.launcher_id,
            NftStateLayer::new(self.metadata, self.metadata_updater_puzzle_hash, p2_puzzle),
        )
    }

    /// Parses the child of a [`MetadataSingletonInfo`] from the p2 spend.
    ///
    /// The [`NftStateLayer`] requires the p2 spend to create exactly one odd-amount coin, and runs
    /// the metadata updater if it outputs an `UPDATE_NFT_METADATA` condition. The returned info has
    /// the metadata after the update.
    ///
    /// Returns the child info along with the odd-amount `CREATE_COIN` condition that created it,
    /// [`None`] if the spend melts the singleton instead, or [`DriverError::MissingChild`] if it does
    /// neither.
    pub fn child_from_p2_spend(
        &self,
        allocator: &mut Allocator,
        spend: Spend,
    ) -> Result<Option<(Self, CreateCoin<NodePtr>)>, DriverError> {
        self.child_from_p2_spend_with_budget(allocator, spend, &mut CostBudget::for_runs(1))
    }

    /// Parses the child of a [`MetadataSingletonInfo`] like [`child_from_p2_spend`](Self::child_from_p2_spend),
    /// drawing the cost of running the p2 spend and metadata updater from the budget.
    pub(crate) fn child_from_p2_spend_with_budget(
        &self,
        allocator: &mut Allocator,
        spend: Spend,
        budget: &mut CostBudget,
    ) -> Result<Option<(Self, CreateCoin<NodePtr>)>, DriverError> {
        let conditions = budget.run_conditions(allocator, spend.puzzle, spend.solution)?;

        let mut create_coin = None;
        let mut new_metadata = None;
        let mut melted = false;

        for mut condition in conditions {
            // The state layer hashes the destination atom, but the singleton
            // discards it on melt. It needn't be a 32-byte puzzle hash.
            if let Condition::Other(raw) = condition
                && let Ok((_, (destination, (amount, _)))) =
                    <(MatchByte<51>, (NodePtr, (NodePtr, NodePtr)))>::from_clvm(allocator, raw)
                && allocator.decode_atom(&destination).is_ok()
                && allocator
                    .decode_atom(&amount)
                    .is_ok_and(|atom| atom.as_ref() == (-113_i8).to_be_bytes())
            {
                condition =
                    Condition::MeltSingleton(chia_sdk_types::conditions::MeltSingleton::new(None));
            }

            let conflict = match condition {
                Condition::MeltSingleton(_) | Condition::RunCatTail(_) => {
                    let conflict = melted || create_coin.is_some();
                    melted = true;
                    conflict
                }
                Condition::CreateCoin(condition) if condition.amount % 2 == 1 => {
                    melted || create_coin.replace(condition).is_some()
                }
                Condition::UpdateNftMetadata(condition) => {
                    new_metadata.replace(condition).is_some()
                }
                _ => false,
            };
            if conflict {
                return Err(DriverError::ConflictingMetadataSingletonConditions);
            }
        }

        let Some(create_coin) = create_coin else {
            return if melted {
                Ok(None)
            } else {
                Err(DriverError::MissingChild)
            };
        };

        let mut info = *self;

        if let Some(new_metadata) = new_metadata {
            let metadata_info = run_metadata_updater_with_budget(
                allocator,
                &self.metadata,
                self.metadata_updater_puzzle_hash,
                new_metadata.updater_puzzle_reveal,
                new_metadata.updater_solution,
                budget,
            )?;
            info.metadata = metadata_info.new_metadata;
            info.metadata_updater_puzzle_hash = metadata_info.new_updater_puzzle_hash;
        }

        info.p2_puzzle_hash = create_coin.puzzle_hash;

        Ok(Some((info, create_coin)))
    }
}

impl SingletonInfo for MetadataSingletonInfo {
    fn launcher_id(&self) -> Bytes32 {
        self.launcher_id
    }

    fn inner_puzzle_hash(&self) -> TreeHash {
        self.into_layers(TreeHash::from(self.p2_puzzle_hash))
            .inner_puzzle
            .tree_hash()
    }
}

/// A singleton with an [`NftStateLayer`] around its p2 puzzle, but no
/// [`NftOwnershipLayer`](crate::NftOwnershipLayer). See [`MetadataSingletonInfo`].
///
/// NFT0 (v0) NFTs and the reference wallet's data layer stores have this shape, and can be offered
/// and requested in offers, keyed by launcher id.
pub type MetadataSingleton = Singleton<MetadataSingletonInfo>;

impl MetadataSingleton {
    /// Creates a new [`MetadataSingleton`] that represents a child of this one.
    pub fn child(&self, p2_puzzle_hash: Bytes32, metadata: HashedPtr, amount: u64) -> Self {
        self.child_with(
            MetadataSingletonInfo {
                metadata,
                p2_puzzle_hash,
                ..self.info
            },
            amount,
        )
    }

    /// Spends this singleton with the provided inner spend, adding it to the [`SpendContext`].
    ///
    /// Returns the child, which is inferred from the inner spend's conditions with
    /// [`MetadataSingletonInfo::child_from_p2_spend`], or [`None`] if the spend melts the singleton.
    pub fn spend(
        &self,
        ctx: &mut SpendContext,
        inner_spend: Spend,
    ) -> Result<Option<Self>, DriverError> {
        let layers = self.info.into_layers(inner_spend.puzzle);

        let spend = layers.construct_spend(
            ctx,
            SingletonSolution {
                lineage_proof: self.proof,
                amount: self.coin.amount,
                inner_solution: NftStateLayerSolution {
                    inner_solution: inner_spend.solution,
                },
            },
        )?;

        let child = self.info.child_from_p2_spend(ctx, inner_spend)?;
        ctx.spend(self.coin, spend)?;
        Ok(child.map(|(info, create_coin)| self.child_with(info, create_coin.amount)))
    }

    /// Spends this singleton with a [`Layer`] that supports [`SpendWithConditions`].
    ///
    /// Returns the child, or [`None`] if the conditions melt the singleton.
    pub fn spend_with<I>(
        &self,
        ctx: &mut SpendContext,
        inner: &I,
        conditions: Conditions,
    ) -> Result<Option<Self>, DriverError>
    where
        I: SpendWithConditions,
    {
        let inner_spend = inner.spend_with_conditions(ctx, conditions)?;
        self.spend(ctx, inner_spend)
    }

    /// Transfers this singleton to a new p2 puzzle hash, which the child is hinted with.
    pub fn transfer<I>(
        self,
        ctx: &mut SpendContext,
        inner: &I,
        p2_puzzle_hash: Bytes32,
        extra_conditions: Conditions,
    ) -> Result<Self, DriverError>
    where
        I: SpendWithConditions,
    {
        let memos = ctx.hint(p2_puzzle_hash)?;

        self.spend_with(
            ctx,
            inner,
            extra_conditions.create_coin(p2_puzzle_hash, self.coin.amount, memos),
        )?
        .ok_or(DriverError::MissingChild)
    }

    /// Transfers this singleton to a new p2 puzzle hash and runs the metadata updater with the
    /// provided spend, such as one from [`MetadataUpdate::spend`](crate::MetadataUpdate::spend).
    ///
    /// Returns [`DriverError::MetadataNotUpdated`] if the default metadata updater would ignore the
    /// update. See [`MetadataUpdate`](crate::MetadataUpdate).
    pub fn transfer_with_metadata<I>(
        self,
        ctx: &mut SpendContext,
        inner: &I,
        p2_puzzle_hash: Bytes32,
        metadata_update: Spend,
        extra_conditions: Conditions,
    ) -> Result<Self, DriverError>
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
        )?
        .ok_or(DriverError::MissingChild)
    }

    /// Spends this singleton with the settlement puzzle as its p2 puzzle, with the provided
    /// notarized payments. This only works if it has been sent to the settlement puzzle already.
    ///
    /// Returns [`DriverError::MissingChild`] if the payments don't include an odd-amount coin.
    pub fn unlock_settlement(
        self,
        ctx: &mut SpendContext,
        notarized_payments: Vec<NotarizedPayment>,
    ) -> Result<Self, DriverError> {
        let inner_spend = SettlementLayer
            .construct_spend(ctx, SettlementPaymentsSolution { notarized_payments })?;

        self.spend(ctx, inner_spend)?
            .ok_or(DriverError::MissingChild)
    }

    /// Parses the child of a [`MetadataSingleton`] from the parent coin spend.
    ///
    /// This runs the metadata updater if the p2 spend outputs an `UPDATE_NFT_METADATA` condition,
    /// so that the child has the right metadata.
    ///
    /// Returns [`None`] if the parent isn't a [`MetadataSingleton`] or was melted, and
    /// [`DriverError::MissingChild`] if it was spent without creating an odd-amount child or melting.
    pub fn parse_child(
        allocator: &mut Allocator,
        parent_coin: Coin,
        parent_puzzle: Puzzle,
        parent_solution: NodePtr,
    ) -> Result<Option<Self>, DriverError> {
        Self::parse_child_with_budget(
            allocator,
            parent_coin,
            parent_puzzle,
            parent_solution,
            &mut CostBudget::for_runs(1),
        )
    }

    /// Parses the child of a [`MetadataSingleton`] like [`parse_child`](Self::parse_child), drawing the cost of
    /// running the p2 spend and metadata updater from the budget.
    pub(crate) fn parse_child_with_budget(
        allocator: &mut Allocator,
        parent_coin: Coin,
        parent_puzzle: Puzzle,
        parent_solution: NodePtr,
        budget: &mut CostBudget,
    ) -> Result<Option<Self>, DriverError> {
        let Some((parent, p2_puzzle, p2_solution)) =
            Self::parse(allocator, parent_coin, parent_puzzle, parent_solution)?
        else {
            return Ok(None);
        };

        let child = parent.info.child_from_p2_spend_with_budget(
            allocator,
            Spend::new(p2_puzzle.ptr(), p2_solution),
            budget,
        )?;
        Ok(child.map(|(info, create_coin)| parent.child_with(info, create_coin.amount)))
    }

    /// Parses a [`MetadataSingleton`] and its p2 spend from a coin spend.
    ///
    /// Returns [`None`] if the puzzle isn't a [`MetadataSingleton`].
    pub fn parse(
        allocator: &Allocator,
        coin: Coin,
        puzzle: Puzzle,
        solution: NodePtr,
    ) -> Result<Option<(Self, Puzzle, NodePtr)>, DriverError> {
        let Some((info, p2_puzzle)) = MetadataSingletonInfo::parse(allocator, puzzle)? else {
            return Ok(None);
        };

        let solution = MetadataSingletonLayers::<Puzzle>::parse_solution(allocator, solution)?;

        Ok(Some((
            Self::new(coin, solution.lineage_proof, info),
            p2_puzzle,
            solution.inner_solution.inner_solution,
        )))
    }
}

impl Launcher {
    /// Spends this launcher to create an eve [`MetadataSingleton`], whose metadata layer wraps the
    /// p2 puzzle hash.
    ///
    /// Returns the conditions that the launcher's parent must output, and the unspent eve singleton.
    pub fn create_eve_metadata_singleton(
        self,
        ctx: &mut SpendContext,
        metadata: HashedPtr,
        metadata_updater_puzzle_hash: Bytes32,
        p2_puzzle_hash: Bytes32,
    ) -> Result<(Conditions, MetadataSingleton), DriverError> {
        let amount = self.singleton_amount();
        if amount.is_multiple_of(2) {
            return Err(DriverError::InvalidMetadataSingletonAmount(amount));
        }

        let launcher_coin = self.coin();

        let info = MetadataSingletonInfo::new(
            launcher_coin.coin_id(),
            metadata,
            metadata_updater_puzzle_hash,
            p2_puzzle_hash,
        );

        let (conditions, eve_coin) = self.spend(ctx, info.inner_puzzle_hash().into(), ())?;

        let proof = Proof::Eve(EveProof {
            parent_parent_coin_info: launcher_coin.parent_coin_info,
            parent_amount: launcher_coin.amount,
        });

        Ok((conditions, MetadataSingleton::new(eve_coin, proof, info)))
    }
}

#[cfg(test)]
mod tests {
    use chia_puzzle_types::{Memos, nft::NftMetadata};
    use chia_puzzles::NFT_METADATA_UPDATER_DEFAULT_HASH;
    use chia_sdk_test::Simulator;
    use chia_sdk_types::conditions::{NewMetadataInfo, NewMetadataOutput};
    use clvm_traits::clvm_quote;

    use crate::{MetadataUpdate, NftInfo, NftMint, StandardLayer, UriKind};

    use super::*;

    /// The data layer wallet's metadata updater, which returns its solution as the new metadata.
    const ACS_MU: u8 = 11;

    fn parse_spend(
        ctx: &mut SpendContext,
        sim: &Simulator,
        coin: Coin,
    ) -> anyhow::Result<(Puzzle, NodePtr)> {
        let coin_spend = sim.coin_spend(coin.coin_id()).expect("the coin was spent");
        let puzzle = ctx.alloc(&coin_spend.puzzle_reveal)?;
        let solution = ctx.alloc(&coin_spend.solution)?;
        Ok((Puzzle::parse(ctx, puzzle), solution))
    }

    #[test]
    fn test_metadata_singleton_lifecycle() -> anyhow::Result<()> {
        let mut sim = Simulator::new();
        let ctx = &mut SpendContext::new();

        let alice = sim.bls(1);
        let alice_p2 = StandardLayer::new(alice.pk);
        let bob = sim.bls(0);
        let bob_p2 = StandardLayer::new(bob.pk);

        let mut metadata = NftMetadata::default();
        metadata.data_uris.push("example.com".to_string());
        let metadata = ctx.alloc_hashed(&metadata)?;

        let (launch, eve) = Launcher::new(alice.coin.coin_id(), 1).create_eve_metadata_singleton(
            ctx,
            metadata,
            NFT_METADATA_UPDATER_DEFAULT_HASH.into(),
            alice.puzzle_hash,
        )?;
        alice_p2.spend(ctx, alice.coin, launch)?;

        // The eve spend is parsed into the same child that spending it returns
        let child = eve.transfer(ctx, &alice_p2, bob.puzzle_hash, Conditions::new())?;
        sim.spend_coins(ctx.take(), &[alice.sk])?;

        let (puzzle, solution) = parse_spend(ctx, &sim, eve.coin)?;
        let parsed = MetadataSingleton::parse_child(ctx, eve.coin, puzzle, solution)?
            .expect("the parent is a metadata singleton");
        assert_eq!(parsed, child);
        assert_eq!(parsed.info.p2_puzzle_hash, bob.puzzle_hash);
        assert!(sim.coin_state(child.coin.coin_id()).is_some());

        let (parsed, p2_puzzle, _) = MetadataSingleton::parse(ctx, eve.coin, puzzle, solution)?
            .expect("the coin is a metadata singleton");
        assert_eq!(parsed, eve);
        assert_eq!(p2_puzzle.curried_puzzle_hash(), alice.puzzle_hash.into());

        // Without an ownership layer, the puzzle isn't an NFT
        assert!(NftInfo::parse(ctx, puzzle)?.is_none());

        // The metadata has no entry for license URIs, so the updater would ignore this one
        let update = MetadataUpdate {
            kind: UriKind::License,
            uri: "another.com".to_string(),
        }
        .spend(ctx)?;
        assert!(matches!(
            child.transfer_with_metadata(ctx, &bob_p2, bob.puzzle_hash, update, Conditions::new(),),
            Err(DriverError::MetadataNotUpdated)
        ));

        // Updating the metadata prepends the URI, which the parsed child includes
        let update = MetadataUpdate {
            kind: UriKind::Data,
            uri: "another.com".to_string(),
        }
        .spend(ctx)?;
        let updated = child.transfer_with_metadata(
            ctx,
            &bob_p2,
            bob.puzzle_hash,
            update,
            Conditions::new(),
        )?;
        sim.spend_coins(ctx.take(), &[bob.sk])?;

        let (puzzle, solution) = parse_spend(ctx, &sim, child.coin)?;
        let parsed = MetadataSingleton::parse_child(ctx, child.coin, puzzle, solution)?
            .expect("the parent is a metadata singleton");
        assert_eq!(parsed, updated);
        assert_ne!(parsed.info.metadata, child.info.metadata);

        let metadata = NftMetadata::from_clvm(&**ctx, parsed.info.metadata.ptr())?;
        assert_eq!(metadata.data_uris, ["another.com", "example.com"]);

        Ok(())
    }

    #[rstest::rstest]
    fn test_datalayer_store_root_update(
        #[values(false, true)] extra_arg: bool,
    ) -> anyhow::Result<()> {
        let mut sim = Simulator::new();
        let ctx = &mut SpendContext::new();

        let alice = sim.bls(1);
        let alice_p2 = StandardLayer::new(alice.pk);

        let acs_mu = ctx.alloc(&ACS_MU)?;
        let acs_mu_hash: Bytes32 = ctx.tree_hash(acs_mu).into();

        let old_root = Bytes32::new([1; 32]);
        let new_root = Bytes32::new([2; 32]);
        let metadata = ctx.alloc_hashed(&(old_root, ()))?;

        let (launch, eve) = Launcher::new(alice.coin.coin_id(), 1).create_eve_metadata_singleton(
            ctx,
            metadata,
            acs_mu_hash,
            alice.puzzle_hash,
        )?;
        alice_p2.spend(ctx, alice.coin, launch)?;

        // The reference wallet updates a store's root by revealing the updater with its new
        // metadata, updater puzzle hash, and conditions as the solution
        let next_updater = if extra_arg {
            NFT_METADATA_UPDATER_DEFAULT_HASH.into()
        } else {
            acs_mu_hash
        };
        let update_solution = ctx.alloc(&NewMetadataOutput {
            metadata_info: NewMetadataInfo {
                new_metadata: (new_root, ()),
                new_updater_puzzle_hash: next_updater,
            },
            conditions: (),
        })?;
        let child = if extra_arg {
            let update = ctx.alloc(&clvm_traits::clvm_list!(-24, acs_mu, update_solution, ()))?;
            eve.transfer(
                ctx,
                &alice_p2,
                alice.puzzle_hash,
                Conditions::new().with(Condition::Other(update)),
            )?
        } else {
            eve.transfer_with_metadata(
                ctx,
                &alice_p2,
                alice.puzzle_hash,
                Spend::new(acs_mu, update_solution),
                Conditions::new(),
            )?
        };
        sim.spend_coins(ctx.take(), &[alice.sk])?;

        let (puzzle, solution) = parse_spend(ctx, &sim, eve.coin)?;
        let parsed = MetadataSingleton::parse_child(ctx, eve.coin, puzzle, solution)?
            .expect("the parent is a metadata singleton");
        assert_eq!(parsed, child);
        assert_eq!(parsed.info.metadata_updater_puzzle_hash, next_updater);
        assert_eq!(
            <(Bytes32, ())>::from_clvm(&**ctx, parsed.info.metadata.ptr())?,
            (new_root, ())
        );
        assert!(sim.coin_state(child.coin.coin_id()).is_some());

        Ok(())
    }

    #[test]
    fn test_nfts_with_an_ownership_layer_are_not_metadata_singletons() -> anyhow::Result<()> {
        let mut sim = Simulator::new();
        let ctx = &mut SpendContext::new();

        let alice = sim.bls(1);
        let alice_p2 = StandardLayer::new(alice.pk);

        let metadata = ctx.alloc_hashed(&NftMetadata::default())?;
        let mint = NftMint::new(metadata, alice.puzzle_hash, 300, None);
        let (mint_nft, nft) = Launcher::new(alice.coin.coin_id(), 1).mint_nft(ctx, &mint)?;
        alice_p2.spend(ctx, alice.coin, mint_nft)?;
        let _nft = nft.transfer(ctx, &alice_p2, alice.puzzle_hash, Conditions::new())?;
        sim.spend_coins(ctx.take(), &[alice.sk])?;

        let (puzzle, solution) = parse_spend(ctx, &sim, nft.coin)?;
        assert!(MetadataSingletonInfo::parse(ctx, puzzle)?.is_none());
        assert!(MetadataSingleton::parse_child(ctx, nft.coin, puzzle, solution)?.is_none());

        Ok(())
    }

    #[test]
    fn test_metadata_singleton_rejects_conflicting_conditions() -> anyhow::Result<()> {
        let ctx = &mut SpendContext::new();
        let odd = || Conditions::new().create_coin(Bytes32::default(), 1, Memos::None);
        let update = MetadataUpdate {
            kind: UriKind::Data,
            uri: "example.com".to_string(),
        }
        .spend(ctx)?;
        for conditions in [
            odd().create_coin(Bytes32::new([1; 32]), 1, Memos::None),
            odd().melt_singleton(None),
            odd().run_cat_tail(None, NodePtr::NIL, NodePtr::NIL),
            Conditions::new().melt_singleton(None).melt_singleton(None),
            odd()
                .update_nft_metadata(update.puzzle, update.solution)
                .update_nft_metadata(update.puzzle, update.solution),
        ] {
            let puzzle = ctx.alloc(&clvm_quote!(conditions))?;
            let hash = ctx.tree_hash(puzzle).into();
            let (_, eve) = Launcher::new(Bytes32::default(), 1).create_eve_metadata_singleton(
                ctx,
                HashedPtr::NIL,
                NFT_METADATA_UPDATER_DEFAULT_HASH.into(),
                hash,
            )?;
            let _ = ctx.take();
            let inner = Spend::new(puzzle, NodePtr::NIL);
            assert!(matches!(
                eve.spend(ctx, inner),
                Err(DriverError::ConflictingMetadataSingletonConditions)
            ));
            assert!(ctx.take().is_empty());
            let spend = eve.info.into_layers(puzzle).construct_spend(
                ctx,
                SingletonSolution {
                    lineage_proof: eve.proof,
                    amount: 1,
                    inner_solution: NftStateLayerSolution {
                        inner_solution: NodePtr::NIL,
                    },
                },
            )?;
            let outer = Puzzle::parse(ctx, spend.puzzle);
            assert!(matches!(
                MetadataSingleton::parse_child(ctx, eve.coin, outer, spend.solution),
                Err(DriverError::ConflictingMetadataSingletonConditions)
            ));
        }
        Ok(())
    }

    #[test]
    fn test_child_requires_an_odd_coin() -> anyhow::Result<()> {
        let ctx = &mut SpendContext::new();

        let info = MetadataSingletonInfo::new(
            Bytes32::new([1; 32]),
            ctx.alloc_hashed(&())?,
            NFT_METADATA_UPDATER_DEFAULT_HASH.into(),
            Bytes32::new([2; 32]),
        );

        let conditions = Conditions::new().create_coin(Bytes32::new([3; 32]), 2, Memos::None);
        let puzzle = ctx.alloc(&clvm_quote!(conditions))?;

        assert!(matches!(
            info.child_from_p2_spend(ctx, Spend::new(puzzle, NodePtr::NIL)),
            Err(DriverError::MissingChild)
        ));

        // Melting isn't an error, but there's no child
        let conditions = Conditions::new().melt_singleton(None);
        let puzzle = ctx.alloc(&clvm_quote!(conditions))?;

        assert!(
            info.child_from_p2_spend(ctx, Spend::new(puzzle, NodePtr::NIL))?
                .is_none()
        );

        Ok(())
    }
}
