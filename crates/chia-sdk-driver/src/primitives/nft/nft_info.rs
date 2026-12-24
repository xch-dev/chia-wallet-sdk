use chia_protocol::Bytes32;
use chia_puzzle_types::nft::{NftOwnershipLayerArgs, NftStateLayerArgs};
use chia_puzzles::NFT_STATE_LAYER_HASH;
use chia_sdk_types::{
    Condition, Mod,
    conditions::{CreateCoin, TradePrice, TransferNft},
};
use clvm_traits::FromClvm;
use clvm_utils::{ToTreeHash, TreeHash};
use clvmr::{Allocator, NodePtr, SExp};

use crate::{
    CostBudget, DriverError, HashedPtr, Layer, NftOwnershipLayer, NftStateLayer, Puzzle,
    RoyaltyTransferLayer, SingletonInfo, SingletonLayer, Spend, run_metadata_updater_with_budget,
};

/// The opcode of the [`TransferNft`] condition, which is handled by the NFT ownership layer.
const TRANSFER_NFT_OPCODE: i8 = -10;

/// The layers of a standard NFT puzzle, from outermost to innermost: a [`SingletonLayer`],
/// [`NftStateLayer`] (with metadata `M`), [`NftOwnershipLayer`] (with a [`RoyaltyTransferLayer`]),
/// and the p2 puzzle `I`.
pub type StandardNftLayers<M, I> =
    SingletonLayer<NftStateLayer<M, NftOwnershipLayer<RoyaltyTransferLayer, I>>>;

/// Information needed to construct the outer puzzle of an NFT.
/// It does not include the inner puzzle, which must be stored separately.
///
/// This type can be used on its own for parsing, or as part of the [`Nft`](crate::Nft) primitive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NftInfo {
    /// The coin id of the launcher coin that created this NFT's singleton.
    pub launcher_id: Bytes32,

    /// The metadata stored in the [`NftStateLayer`]. This can only be updated by
    /// going through the [`metadata_updater_puzzle_hash`](NftInfo::metadata_updater_puzzle_hash).
    pub metadata: HashedPtr,

    /// The puzzle hash of the metadata updater. This is used to update the metadata of the NFT.
    /// This is typically [`NFT_METADATA_UPDATER_DEFAULT_HASH`](chia_puzzles::NFT_METADATA_UPDATER_DEFAULT_HASH),
    /// which ensures the [`NftMetadata`](chia_puzzle_types::nft::NftMetadata) object remains immutable
    /// except for prepending additional URIs.
    ///
    /// A custom metadata updater can be used, however support in existing wallets and display
    /// services may be limited.
    pub metadata_updater_puzzle_hash: Bytes32,

    /// The current assigned owner of the NFT, if any. This is managed by the [`NftOwnershipLayer`].
    ///
    /// Historically this was always a DID, although it's possible to assign any singleton including a vault.
    ///
    /// It's intended to unassign the owner after transferring to an external wallet or creating an offer.
    pub current_owner: Option<Bytes32>,

    /// The puzzle hash to which royalties will be paid out to in offers involving this NFT.
    /// This is required even if the royalty is 0. Currently, all NFTs must use the default [`RoyaltyTransferLayer`],
    /// however this may change in the future.
    pub royalty_puzzle_hash: Bytes32,

    /// The royalty percentage to be paid out to the [`royalty_puzzle_hash`](NftInfo::royalty_puzzle_hash)
    /// in offers involving this NFT.
    /// This is represented as hundredths of a percent, so 300 is 3%.
    pub royalty_basis_points: u16,

    /// The hash of the inner puzzle to this NFT.
    /// If you encode this puzzle hash as bech32m, it's the same as the current owner's address.
    pub p2_puzzle_hash: Bytes32,
}

impl NftInfo {
    /// Creates a new [`NftInfo`] from its fields.
    pub fn new(
        launcher_id: Bytes32,
        metadata: HashedPtr,
        metadata_updater_puzzle_hash: Bytes32,
        current_owner: Option<Bytes32>,
        royalty_puzzle_hash: Bytes32,
        royalty_basis_points: u16,
        p2_puzzle_hash: Bytes32,
    ) -> Self {
        Self {
            launcher_id,
            metadata,
            metadata_updater_puzzle_hash,
            current_owner,
            royalty_puzzle_hash,
            royalty_basis_points,
            p2_puzzle_hash,
        }
    }

    /// Parses an [`NftInfo`] from a [`Puzzle`] by extracting the [`NftStateLayer`] and [`NftOwnershipLayer`].
    ///
    /// This will return a tuple of the [`NftInfo`] and its p2 puzzle.
    ///
    /// If the puzzle is not an NFT, this will return [`None`] instead of an error.
    /// However, if the puzzle should have been an NFT but had a parsing error, this will return an error.
    pub fn parse(
        allocator: &Allocator,
        puzzle: Puzzle,
    ) -> Result<Option<(Self, Puzzle)>, DriverError> {
        let Some(layers) = StandardNftLayers::<HashedPtr, Puzzle>::parse_puzzle(allocator, puzzle)?
        else {
            return Ok(None);
        };

        // The royalty transfer layer curries in its own copy of the launcher id, which must match the singleton.
        // Otherwise, the info wouldn't represent the puzzle that was parsed.
        if layers.inner_puzzle.inner_puzzle.transfer_layer.launcher_id != layers.launcher_id {
            return Err(DriverError::InvalidSingletonStruct);
        }

        let p2_puzzle = layers.inner_puzzle.inner_puzzle.inner_puzzle;

        Ok(Some((Self::from_layers(&layers), p2_puzzle)))
    }

    /// Extracts the [`NftInfo`] from parsed [`StandardNftLayers`], hashing the p2 puzzle.
    ///
    /// Unlike [`NftInfo::parse`], this doesn't check that the launcher ids of the layers match.
    pub fn from_layers<I>(layers: &StandardNftLayers<HashedPtr, I>) -> Self
    where
        I: ToTreeHash,
    {
        Self {
            launcher_id: layers.launcher_id,
            metadata: layers.inner_puzzle.metadata,
            metadata_updater_puzzle_hash: layers.inner_puzzle.metadata_updater_puzzle_hash,
            current_owner: layers.inner_puzzle.inner_puzzle.current_owner,
            royalty_puzzle_hash: layers
                .inner_puzzle
                .inner_puzzle
                .transfer_layer
                .royalty_puzzle_hash,
            royalty_basis_points: layers
                .inner_puzzle
                .inner_puzzle
                .transfer_layer
                .royalty_basis_points,
            p2_puzzle_hash: layers
                .inner_puzzle
                .inner_puzzle
                .inner_puzzle
                .tree_hash()
                .into(),
        }
    }

    /// Constructs the [`StandardNftLayers`] for this NFT around the given p2 puzzle.
    #[must_use]
    pub fn into_layers<I>(self, p2_puzzle: I) -> StandardNftLayers<HashedPtr, I> {
        SingletonLayer::new(
            self.launcher_id,
            NftStateLayer::new(
                self.metadata,
                self.metadata_updater_puzzle_hash,
                NftOwnershipLayer::new(
                    self.current_owner,
                    RoyaltyTransferLayer::new(
                        self.launcher_id,
                        self.royalty_puzzle_hash,
                        self.royalty_basis_points,
                    ),
                    p2_puzzle,
                ),
            ),
        )
    }

    /// Parses the child of an [`NftInfo`] from the p2 spend.
    ///
    /// This will automatically run the transfer program or metadata updater, if
    /// they are revealed in the p2 spend's output conditions. This way the returned
    /// [`NftInfo`] will have the correct owner (if present) and metadata.
    ///
    /// Returns the child info along with the odd-amount `CREATE_COIN` condition that created it.
    /// If there are several such conditions, the last one is used. Returns
    /// [`DriverError::MissingChild`] if there are none.
    pub fn child_from_p2_spend(
        &self,
        allocator: &mut Allocator,
        spend: Spend,
    ) -> Result<(Self, CreateCoin<NodePtr>), DriverError> {
        self.child_and_transfer_from_p2_spend(allocator, spend, &mut CostBudget::unmetered())
            .map(|(info, create_coin, _)| (info, create_coin))
    }

    pub(crate) fn child_and_transfer_from_p2_spend(
        &self,
        allocator: &mut Allocator,
        spend: Spend,
        budget: &mut CostBudget,
    ) -> Result<(Self, CreateCoin<NodePtr>, Option<TransferNft>), DriverError> {
        let output = budget.run(allocator, spend.puzzle, spend.solution)?;
        budget.charge_conditions(allocator, output)?;
        let conditions = Vec::<Condition>::from_clvm(allocator, output)?;

        let mut create_coin = None;
        let mut new_owner = None;
        let mut new_metadata = None;

        for condition in conditions {
            match condition {
                Condition::CreateCoin(condition) if condition.amount % 2 == 1 => {
                    create_coin = Some(condition);
                }
                Condition::TransferNft(condition) => {
                    new_owner = Some(condition);
                }
                Condition::UpdateNftMetadata(condition) => {
                    new_metadata = Some(condition);
                }
                Condition::Other(condition) => {
                    if let Some(condition) = parse_short_transfer(allocator, condition)? {
                        new_owner = Some(condition);
                    }
                }
                _ => {}
            }
        }

        let Some(create_coin) = create_coin else {
            return Err(DriverError::MissingChild);
        };

        let mut info = *self;

        if let Some(new_owner) = &new_owner {
            info.current_owner = new_owner.launcher_id;
        }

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

        Ok((info, create_coin, new_owner))
    }
}

/// Parses a transfer condition that has the opcode of [`TransferNft`], but not all of its arguments.
///
/// The transfer program only needs the inner puzzle hash of the new owner if it assigns one, so
/// `(-10 () ())` unassigns the owner even though there's an argument missing. Without any
/// arguments, the owner isn't changed. If any of the trade prices can't
/// be parsed, all of them are left out.
///
/// Returns `None` if the owner isn't changed or it's a different condition.
fn parse_short_transfer(
    allocator: &Allocator,
    condition: NodePtr,
) -> Result<Option<TransferNft>, DriverError> {
    let SExp::Pair(opcode, arguments) = allocator.sexp(condition) else {
        return Ok(None);
    };

    if !matches!(allocator.sexp(opcode), SExp::Atom)
        || allocator.atom(opcode).as_ref() != TRANSFER_NFT_OPCODE.to_be_bytes()
    {
        return Ok(None);
    }

    let SExp::Pair(launcher_id, arguments) = allocator.sexp(arguments) else {
        return Ok(None);
    };

    let launcher_id = Option::<Bytes32>::from_clvm(allocator, launcher_id)?;
    let trade_prices = <(Vec<TradePrice>, NodePtr)>::from_clvm(allocator, arguments)
        .map(|(trade_prices, _)| trade_prices)
        .unwrap_or_default();

    Ok(Some(TransferNft::new(launcher_id, trade_prices, None)))
}

impl SingletonInfo for NftInfo {
    fn launcher_id(&self) -> Bytes32 {
        self.launcher_id
    }

    fn inner_puzzle_hash(&self) -> TreeHash {
        NftStateLayerArgs {
            mod_hash: NFT_STATE_LAYER_HASH.into(),
            metadata: self.metadata.tree_hash(),
            metadata_updater_puzzle_hash: self.metadata_updater_puzzle_hash,
            inner_puzzle: NftOwnershipLayerArgs::curry_tree_hash(
                self.current_owner,
                RoyaltyTransferLayer::new(
                    self.launcher_id,
                    self.royalty_puzzle_hash,
                    self.royalty_basis_points,
                )
                .tree_hash(),
                self.p2_puzzle_hash.into(),
            ),
        }
        .curry_tree_hash()
    }
}

#[cfg(test)]
mod tests {
    use chia_puzzle_types::nft::NftMetadata;
    use chia_sdk_test::Simulator;
    use chia_sdk_types::{Conditions, conditions::TransferNft};
    use clvm_traits::{ToClvm, clvm_list};

    use crate::{
        IntermediateLauncher, Launcher, NftMint, SingletonInfo, SpendContext, StandardLayer,
    };

    use super::*;

    #[test]
    fn test_parse_nft_info() -> anyhow::Result<()> {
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
        let original_nft = nft;
        let _nft = nft.transfer(ctx, &alice_p2, alice.puzzle_hash, Conditions::new())?;

        sim.spend_coins(ctx.take(), &[alice.sk])?;

        let puzzle_reveal = sim
            .puzzle_reveal(original_nft.coin.coin_id())
            .expect("missing nft puzzle");

        let mut allocator = Allocator::new();
        let ptr = puzzle_reveal.to_clvm(&mut allocator)?;
        let puzzle = Puzzle::parse(&allocator, ptr);
        let (nft_info, p2_puzzle) = NftInfo::parse(&allocator, puzzle)?.expect("not an nft");

        assert_eq!(nft_info, original_nft.info);
        assert_eq!(p2_puzzle.curried_puzzle_hash(), alice.puzzle_hash.into());

        Ok(())
    }

    /// The transfer program only reads the rest of the arguments if it assigns a new owner, so
    /// they can be left out when unassigning it.
    #[test]
    fn test_parse_short_transfer_condition() -> anyhow::Result<()> {
        let mut sim = Simulator::new();
        let ctx = &mut SpendContext::new();

        let alice = sim.bls(2);
        let alice_p2 = StandardLayer::new(alice.pk);

        let (create_did, did) =
            Launcher::new(alice.coin.coin_id(), 1).create_simple_did(ctx, &alice_p2)?;
        alice_p2.spend(ctx, alice.coin, create_did)?;

        let metadata = ctx.alloc_hashed(&NftMetadata::default())?;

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

        let owner = Some(did.info.launcher_id);
        assert_eq!(nft.info.current_owner, owner);

        // `(-10)` and `(-10 owner ())` don't change the owner, but `(-10 () ())` clears it.
        let no_arguments = ctx.alloc(&clvm_list!(-10))?;
        let same_owner = ctx.alloc(&clvm_list!(-10, owner, ()))?;
        let no_owner = ctx.alloc(&clvm_list!(-10, (), ()))?;

        let mut nft = nft;

        for (condition, expected_owner) in
            [(no_arguments, owner), (same_owner, owner), (no_owner, None)]
        {
            let memos = ctx.hint(alice.puzzle_hash)?;
            nft = nft.spend_with(
                ctx,
                &alice_p2,
                Conditions::new()
                    .create_coin(alice.puzzle_hash, 1, memos)
                    .with(Condition::Other(condition)),
            )?;
            assert_eq!(nft.info.current_owner, expected_owner);
        }

        sim.spend_coins(ctx.take(), &[alice.sk])?;

        // This is only the coin that was created if the owner is right.
        assert!(sim.coin_state(nft.coin.coin_id()).is_some());

        Ok(())
    }
}
