use chia_protocol::Bytes32;
use chia_puzzles::NFT_METADATA_UPDATER_DEFAULT_HASH;
use chia_sdk_types::{
    conditions::{NewMetadataInfo, NewMetadataOutput},
    puzzles::NftMetadataUpdater,
    tree_hash_ptr,
};
use clvm_traits::{FromClvm, ToClvm};
use clvmr::{Allocator, NodePtr};

use crate::{CostBudget, DriverError, HashedPtr, Spend, SpendContext};

/// An update that prepends a URI to an NFT's [`NftMetadata`](chia_puzzle_types::nft::NftMetadata)
/// using the default metadata updater puzzle.
///
/// The updater can only prepend to a list of URIs that has an entry in the metadata, even if it's
/// empty. [`NftMetadata`](chia_puzzle_types::nft::NftMetadata) leaves out the entries of empty lists,
/// so an NFT that was minted with it and without any URIs of a kind can never have one added.
///
/// The updater ignores such an update, or one with an empty URI, instead of failing. Spending an NFT
/// that has an [`Action::update_nft`](crate::Action::update_nft) like that returns
/// [`DriverError::MetadataNotUpdated`], and so do
/// [`Nft::transfer_with_metadata`](crate::Nft::transfer_with_metadata) and
/// [`MetadataSingleton::transfer_with_metadata`](crate::MetadataSingleton::transfer_with_metadata).
/// `UPDATE_NFT_METADATA` conditions that are created in another way aren't checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MetadataUpdate {
    /// Which list of URIs to add to.
    pub kind: UriKind,
    /// The URI to prepend to the list.
    pub uri: String,
}

/// The kind of URI in an NFT's [`NftMetadata`](chia_puzzle_types::nft::NftMetadata).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UriKind {
    /// A URI pointing to the NFT's data, such as an image.
    Data,
    /// A URI pointing to the NFT's off-chain metadata JSON.
    Metadata,
    /// A URI pointing to the NFT's license.
    License,
}

impl MetadataUpdate {
    /// Creates a spend of the default metadata updater puzzle that applies this update.
    ///
    /// The result can be passed to [`Nft::transfer_with_metadata`](crate::Nft::transfer_with_metadata)
    /// or used in an `UPDATE_NFT_METADATA` condition. It only works for NFTs that use the default
    /// metadata updater.
    pub fn spend(&self, ctx: &mut SpendContext) -> Result<Spend, DriverError> {
        let solution = ctx.alloc(&match self.kind {
            UriKind::Data => ("u", &self.uri),
            UriKind::Metadata => ("mu", &self.uri),
            UriKind::License => ("lu", &self.uri),
        })?;
        Ok(Spend::new(ctx.alloc_mod::<NftMetadataUpdater>()?, solution))
    }
}

/// Runs an NFT metadata updater puzzle and returns the new metadata and updater puzzle hash.
///
/// This mirrors what the [`NftStateLayer`](crate::NftStateLayer) does when it sees an
/// `UPDATE_NFT_METADATA` condition. Returns [`DriverError::MetadataUpdaterPuzzleHashMismatch`]
/// if `updater_puzzle_reveal` doesn't hash to `current_metadata_updater_puzzle_hash`.
pub fn run_metadata_updater<M>(
    allocator: &mut Allocator,
    current_metadata: &M,
    current_metadata_updater_puzzle_hash: Bytes32,
    updater_puzzle_reveal: NodePtr,
    updater_solution: NodePtr,
) -> Result<NewMetadataInfo<M>, DriverError>
where
    M: ToClvm<Allocator> + FromClvm<Allocator>,
{
    run_metadata_updater_with_budget(
        allocator,
        current_metadata,
        current_metadata_updater_puzzle_hash,
        updater_puzzle_reveal,
        updater_solution,
        &mut CostBudget::for_runs(1),
    )
}

/// Runs the metadata updater for an update that is about to be spent.
///
/// Returns [`DriverError::MetadataNotUpdated`] if the default metadata updater ignores the update,
/// which it does without failing if the metadata doesn't have the key that is being prepended to.
/// Other updaters can return the same metadata on purpose, so they aren't checked.
pub(crate) fn run_new_metadata_update(
    allocator: &mut Allocator,
    current_metadata: HashedPtr,
    current_metadata_updater_puzzle_hash: Bytes32,
    update: Spend,
) -> Result<NewMetadataInfo<HashedPtr>, DriverError> {
    let metadata_info = run_metadata_updater(
        allocator,
        &current_metadata,
        current_metadata_updater_puzzle_hash,
        update.puzzle,
        update.solution,
    )?;

    if current_metadata_updater_puzzle_hash == NFT_METADATA_UPDATER_DEFAULT_HASH.into()
        && metadata_info.new_metadata == current_metadata
    {
        return Err(DriverError::MetadataNotUpdated);
    }

    Ok(metadata_info)
}

/// Runs an NFT metadata updater puzzle like [`run_metadata_updater`], drawing its cost from the budget.
pub(crate) fn run_metadata_updater_with_budget<M>(
    allocator: &mut Allocator,
    current_metadata: &M,
    current_metadata_updater_puzzle_hash: Bytes32,
    updater_puzzle_reveal: NodePtr,
    updater_solution: NodePtr,
    budget: &mut CostBudget,
) -> Result<NewMetadataInfo<M>, DriverError>
where
    M: ToClvm<Allocator> + FromClvm<Allocator>,
{
    // The state layer hashes the reveal and the new metadata, so neither can be large on chain either.
    budget.charge_copied(allocator, updater_puzzle_reveal)?;

    if tree_hash_ptr(allocator, updater_puzzle_reveal)
        != current_metadata_updater_puzzle_hash.into()
    {
        return Err(DriverError::MetadataUpdaterPuzzleHashMismatch);
    }

    let metadata_updater_solution: Vec<NodePtr> = vec![
        current_metadata.to_clvm(allocator)?,
        current_metadata_updater_puzzle_hash.to_clvm(allocator)?,
        updater_solution,
    ];
    let metadata_updater_solution = metadata_updater_solution.to_clvm(allocator)?;

    let output = budget.run(allocator, updater_puzzle_reveal, metadata_updater_solution)?;
    let info = NewMetadataOutput::<NodePtr, NodePtr>::from_clvm(allocator, output)?.metadata_info;
    budget.charge_copied(allocator, info.new_metadata)?;

    Ok(NewMetadataInfo {
        new_metadata: M::from_clvm(allocator, info.new_metadata)?,
        new_updater_puzzle_hash: info.new_updater_puzzle_hash,
    })
}

#[cfg(test)]
mod tests {
    use chia_puzzle_types::nft::NftMetadata;
    use clvm_traits::{clvm_list, clvm_tuple};

    use crate::{HashedPtr, cost_budget::shared_tree};

    use super::*;

    const NEW_UPDATER_PUZZLE_HASH: Bytes32 = Bytes32::new([1; 32]);

    /// Runs an updater that returns its solution, so the metadata isn't part of the reveal.
    fn update_to<M>(
        allocator: &mut Allocator,
        current_metadata: &M,
        new_metadata: impl ToClvm<Allocator>,
    ) -> Result<NewMetadataInfo<M>, DriverError>
    where
        M: ToClvm<Allocator> + FromClvm<Allocator>,
    {
        // This is the path of the third argument.
        let updater = 11.to_clvm(allocator)?;
        let solution = NewMetadataOutput {
            metadata_info: NewMetadataInfo {
                new_metadata,
                new_updater_puzzle_hash: NEW_UPDATER_PUZZLE_HASH,
            },
            conditions: (),
        }
        .to_clvm(allocator)?;
        let updater_puzzle_hash = tree_hash_ptr(allocator, updater).into();

        run_metadata_updater(
            allocator,
            current_metadata,
            updater_puzzle_hash,
            updater,
            solution,
        )
    }

    /// The reveal is hashed before it's run, so it's limited even if the hash doesn't match.
    #[test]
    fn test_updater_reveal_is_limited() -> anyhow::Result<()> {
        let mut allocator = Allocator::new();
        let shared = shared_tree(&mut allocator, 1000);

        // Atoms made by `substr` can overlap.
        let bytes = allocator.new_atom(&[1; 1_000_000])?;
        let mut overlapping = NodePtr::NIL;
        for i in 0..2000 {
            let atom = allocator.new_substr(bytes, i, 1_000_000)?;
            overlapping = allocator.new_pair(atom, overlapping)?;
        }

        for reveal in [shared, overlapping] {
            let result = run_metadata_updater(
                &mut allocator,
                &HashedPtr::NIL,
                Bytes32::default(),
                reveal,
                NodePtr::NIL,
            );
            assert!(matches!(result, Err(DriverError::CostBudgetExceeded)));
        }

        Ok(())
    }

    /// The state layer hashes the entire tree of the new metadata, so it can't be too large.
    #[test]
    fn test_new_metadata_with_shared_nodes() -> anyhow::Result<()> {
        let mut allocator = Allocator::new();

        let metadata = shared_tree(&mut allocator, 10);
        let info = update_to(&mut allocator, &HashedPtr::NIL, metadata)?;
        assert_eq!(info.new_metadata, HashedPtr::from_ptr(&allocator, metadata));
        assert_eq!(info.new_updater_puzzle_hash, NEW_UPDATER_PUZZLE_HASH);

        let metadata = shared_tree(&mut allocator, 1000);
        assert!(matches!(
            update_to(&mut allocator, &HashedPtr::NIL, metadata),
            Err(DriverError::CostBudgetExceeded)
        ));

        Ok(())
    }

    #[test]
    fn test_new_metadata_with_repeated_uris() -> anyhow::Result<()> {
        let mut allocator = Allocator::new();
        let uri = allocator.new_atom(&[b'a'; 1_000_000])?;
        let metadata = |uris: usize| clvm_list!(clvm_tuple!("u", vec![uri; uris]));

        // This is already more than what fits in a block when the NFT is spent again.
        let info = update_to(&mut allocator, &NftMetadata::default(), metadata(10))?;
        assert_eq!(info.new_metadata.data_uris.len(), 10);

        assert!(matches!(
            update_to(&mut allocator, &NftMetadata::default(), metadata(2000)),
            Err(DriverError::CostBudgetExceeded)
        ));

        Ok(())
    }
}
