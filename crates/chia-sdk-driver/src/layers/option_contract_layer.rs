use chia_protocol::Bytes32;
use chia_sdk_types::{
    Mod,
    puzzles::{OPTION_CONTRACT_HASH, OptionContractArgs, OptionContractSolution},
};
use clvm_traits::FromClvm;
use clvm_utils::{ToTreeHash, TreeHash};
use clvmr::{Allocator, NodePtr};

use crate::{DriverError, Layer, Puzzle, SpendContext};

/// The option contract [`Layer`] keeps track of the underlying coin and right to exercise the option.
/// It's typically an inner layer of the [`SingletonLayer`](crate::SingletonLayer).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OptionContractLayer<I> {
    /// The coin id of the underlying coin, which is claimed when the option is exercised.
    pub underlying_coin_id: Bytes32,
    /// The tree hash of the delegated puzzle that the underlying coin is spent with when the
    /// option is exercised.
    pub underlying_delegated_puzzle_hash: Bytes32,
    /// The inner puzzle layer, which determines who owns the option.
    pub inner_puzzle: I,
}

impl<I> OptionContractLayer<I> {
    /// Creates an [`OptionContractLayer`] from the underlying coin and the inner puzzle.
    pub fn new(
        underlying_coin_id: Bytes32,
        underlying_delegated_puzzle_hash: Bytes32,
        inner_puzzle: I,
    ) -> Self {
        Self {
            underlying_coin_id,
            underlying_delegated_puzzle_hash,
            inner_puzzle,
        }
    }
}

impl<I> Layer for OptionContractLayer<I>
where
    I: Layer,
    I::Solution: FromClvm<Allocator>,
{
    type Solution = OptionContractSolution<I::Solution>;

    fn parse_puzzle(allocator: &Allocator, puzzle: Puzzle) -> Result<Option<Self>, DriverError> {
        let Some(puzzle) = puzzle.as_curried() else {
            return Ok(None);
        };

        if puzzle.mod_hash != OPTION_CONTRACT_HASH {
            return Ok(None);
        }

        let args = OptionContractArgs::<NodePtr>::from_clvm(allocator, puzzle.args)?;

        if args.mod_hash != OPTION_CONTRACT_HASH.into() {
            return Err(DriverError::InvalidModHash);
        }

        let Some(inner_puzzle) =
            I::parse_puzzle(allocator, Puzzle::parse(allocator, args.inner_puzzle))?
        else {
            return Ok(None);
        };

        Ok(Some(Self {
            underlying_coin_id: args.underlying_coin_id,
            underlying_delegated_puzzle_hash: args.underlying_delegated_puzzle_hash,
            inner_puzzle,
        }))
    }

    fn parse_solution(
        allocator: &Allocator,
        solution: NodePtr,
    ) -> Result<Self::Solution, DriverError> {
        Ok(Self::Solution::from_clvm(allocator, solution)?)
    }

    fn construct_puzzle(&self, ctx: &mut SpendContext) -> Result<NodePtr, DriverError> {
        let inner_puzzle = self.inner_puzzle.construct_puzzle(ctx)?;
        ctx.curry(OptionContractArgs::new(
            self.underlying_coin_id,
            self.underlying_delegated_puzzle_hash,
            inner_puzzle,
        ))
    }

    fn construct_solution(
        &self,
        ctx: &mut SpendContext,
        solution: Self::Solution,
    ) -> Result<NodePtr, DriverError> {
        let inner_solution = self
            .inner_puzzle
            .construct_solution(ctx, solution.inner_solution)?;
        ctx.alloc(&OptionContractSolution::new(inner_solution))
    }
}

impl<I> ToTreeHash for OptionContractLayer<I>
where
    I: ToTreeHash,
    I: ToTreeHash,
{
    fn tree_hash(&self) -> TreeHash {
        let inner_puzzle_hash = self.inner_puzzle.tree_hash();
        OptionContractArgs::new(
            self.underlying_coin_id,
            self.underlying_delegated_puzzle_hash,
            inner_puzzle_hash,
        )
        .curry_tree_hash()
    }
}

#[cfg(test)]
mod tests {
    use chia_puzzle_types::singleton::{SingletonArgs, SingletonStruct};

    use crate::{OptionInfo, SingletonInfo};

    use super::*;

    #[test]
    fn test_option_contract_mod_hash() -> anyhow::Result<()> {
        let ctx = &mut SpendContext::new();

        let info = OptionInfo::new(
            Bytes32::new([1; 32]),
            Bytes32::new([2; 32]),
            Bytes32::new([3; 32]),
            ctx.tree_hash(NodePtr::NIL).into(),
        );

        let puzzle = info.into_layers(Puzzle::parse(ctx, NodePtr::NIL));
        let puzzle = puzzle.construct_puzzle(ctx)?;
        let puzzle = Puzzle::parse(ctx, puzzle);
        assert_eq!(puzzle.curried_puzzle_hash(), info.puzzle_hash());
        assert_eq!(
            OptionInfo::parse(ctx, puzzle)?.map(|(info, _)| info),
            Some(info)
        );

        // The puzzle wraps its outputs with the curried mod hash, so it has to be the real one.
        let mut args = OptionContractArgs::new(
            info.underlying_coin_id,
            info.underlying_delegated_puzzle_hash,
            NodePtr::NIL,
        );
        args.mod_hash = Bytes32::default();
        let option_puzzle = ctx.curry(args)?;

        let puzzle = ctx.curry(SingletonArgs {
            singleton_struct: SingletonStruct::new(info.launcher_id),
            inner_puzzle: option_puzzle,
        })?;
        let puzzle = Puzzle::parse(ctx, puzzle);

        assert!(matches!(
            OptionInfo::parse(ctx, puzzle),
            Err(DriverError::InvalidModHash)
        ));

        Ok(())
    }
}
