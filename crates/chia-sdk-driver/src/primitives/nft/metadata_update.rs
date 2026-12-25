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
        &mut CostBudget::unmetered(),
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
    Ok(NewMetadataOutput::<M, NodePtr>::from_clvm(allocator, output)?.metadata_info)
}

#[cfg(test)]
mod tests {
    use clvm_traits::clvm_quote;

    use crate::{HashedPtr, cost_budget::shared_tree};

    use super::*;

    #[test]
    fn test_updater_reveal_with_shared_nodes() {
        let mut allocator = Allocator::new();
        let reveal = shared_tree(&mut allocator, 1000);

        let result = run_metadata_updater(
            &mut allocator,
            &HashedPtr::NIL,
            Bytes32::default(),
            reveal,
            NodePtr::NIL,
        );
        assert!(matches!(
            result,
            Err(DriverError::MetadataUpdaterPuzzleHashMismatch)
        ));
    }

    #[test]
    fn test_new_metadata_with_shared_nodes() -> anyhow::Result<()> {
        let mut allocator = Allocator::new();
        let metadata = shared_tree(&mut allocator, 1000);
        let new_updater_puzzle_hash = Bytes32::new([1; 32]);

        // An updater that returns fixed metadata, whatever its solution is.
        let updater = clvm_quote!(NewMetadataOutput {
            metadata_info: NewMetadataInfo {
                new_metadata: metadata,
                new_updater_puzzle_hash,
            },
            conditions: (),
        })
        .to_clvm(&mut allocator)?;
        let updater_puzzle_hash = tree_hash_ptr(&allocator, updater).into();

        let info = run_metadata_updater(
            &mut allocator,
            &HashedPtr::NIL,
            updater_puzzle_hash,
            updater,
            NodePtr::NIL,
        )?;
        assert_eq!(info.new_metadata, HashedPtr::from_ptr(&allocator, metadata));
        assert_eq!(info.new_updater_puzzle_hash, new_updater_puzzle_hash);

        Ok(())
    }
}
