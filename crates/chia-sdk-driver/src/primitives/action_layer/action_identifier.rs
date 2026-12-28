use std::collections::{HashMap, hash_map::Entry};

use clvm_utils::TreeHash;
use clvmr::NodePtr;

use crate::{DriverError, SpendContext};

/// Finds out which of a singleton's actions the puzzles in a spend are, by their hashes.
///
/// A spend can repeat an action many times, so each node is only hashed once, and so are the actions to compare it with.
pub(crate) struct ActionIdentifier<K> {
    actions: Vec<(TreeHash, K)>,
    identified: HashMap<NodePtr, (TreeHash, K)>,
}

impl<K> ActionIdentifier<K>
where
    K: Copy,
{
    /// Creates an identifier for the actions with the given puzzle hashes.
    pub(crate) fn new(actions: Vec<(TreeHash, K)>) -> Self {
        Self {
            actions,
            identified: HashMap::new(),
        }
    }

    /// Returns the hash of the puzzle and which action it is, or [`DriverError::InvalidMerkleProof`] if it isn't any of them.
    pub(crate) fn identify(
        &mut self,
        ctx: &SpendContext,
        puzzle: NodePtr,
    ) -> Result<(TreeHash, K), DriverError> {
        match self.identified.entry(puzzle) {
            Entry::Occupied(entry) => Ok(*entry.get()),
            Entry::Vacant(entry) => {
                let puzzle_hash = ctx.tree_hash(puzzle);
                let action = self
                    .actions
                    .iter()
                    .find(|(action_hash, _)| *action_hash == puzzle_hash)
                    .ok_or(DriverError::InvalidMerkleProof)?;
                Ok(*entry.insert(*action))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_nodes_are_identified_once() -> anyhow::Result<()> {
        let ctx = &mut SpendContext::new();
        let [first, second, unknown] = [ctx.alloc(&[1])?, ctx.alloc(&[2])?, ctx.alloc(&[3])?];
        let first_hash = ctx.tree_hash(first);
        let second_hash = ctx.tree_hash(second);
        let mut identifier = ActionIdentifier::new(vec![(first_hash, 'a'), (second_hash, 'b')]);

        for _ in 0..3 {
            assert_eq!(identifier.identify(ctx, first)?, (first_hash, 'a'));
            assert_eq!(identifier.identify(ctx, second)?, (second_hash, 'b'));
            assert!(matches!(
                identifier.identify(ctx, unknown),
                Err(DriverError::InvalidMerkleProof)
            ));
        }
        assert_eq!(identifier.identified.len(), 2);

        Ok(())
    }
}
