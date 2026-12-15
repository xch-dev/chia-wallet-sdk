use chia_puzzles::EXIGENT_METADATA_LAYER_HASH;
use chia_sdk_types::puzzles::{ExigentMetadataLayerArgs, ExigentMetadataLayerSolution};
use clvm_traits::{FromClvm, ToClvm};
use clvm_utils::{ToTreeHash, TreeHash};
use clvmr::{Allocator, NodePtr};

use crate::{DriverError, Layer, Puzzle, SpendContext};

/// The exigent metadata [`Layer`] (EML) holds a piece of metadata that can only be changed by its
/// transfer program. It's the inner puzzle of the singleton layer in a
/// [`Vc`](crate::Vc).
///
/// The inner puzzle must output a magic condition with opcode `-10` on every spend (see
/// [`VcMagicCondition`](chia_sdk_types::puzzles::VcMagicCondition)), which the layer removes and
/// uses as the solution for the transfer program. The transfer program returns the new metadata,
/// the new transfer program hash (or nil to keep the current one), and extra conditions. The odd
/// `CREATE_COIN` output by the inner puzzle is wrapped in the layer again with the new values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExigentMetadataLayer<M, T, I> {
    /// The metadata. For VCs, it's `(proof_provider . proof_hash)`.
    pub metadata: M,
    /// The transfer program layer, which is run with the solution in the magic condition.
    pub transfer_program: T,
    /// The inner puzzle layer.
    pub inner_puzzle: I,
}

impl<M, T, I> ExigentMetadataLayer<M, T, I> {
    /// Creates an [`ExigentMetadataLayer`] from its metadata, transfer program, and inner puzzle.
    pub fn new(metadata: M, transfer_program: T, inner_puzzle: I) -> Self {
        Self {
            metadata,
            transfer_program,
            inner_puzzle,
        }
    }
}

impl<M, T, I> Layer for ExigentMetadataLayer<M, T, I>
where
    M: ToClvm<Allocator> + FromClvm<Allocator>,
    T: Layer,
    I: Layer,
{
    type Solution = ExigentMetadataLayerSolution<I::Solution>;

    fn parse_puzzle(allocator: &Allocator, puzzle: Puzzle) -> Result<Option<Self>, DriverError> {
        let Some(puzzle) = puzzle.as_curried() else {
            return Ok(None);
        };

        if puzzle.mod_hash != EXIGENT_METADATA_LAYER_HASH.into() {
            return Ok(None);
        }

        let args =
            ExigentMetadataLayerArgs::<M, NodePtr, NodePtr>::from_clvm(allocator, puzzle.args)?;

        if args.mod_hash != EXIGENT_METADATA_LAYER_HASH.into() {
            return Err(DriverError::InvalidModHash);
        }

        let transfer_program = Puzzle::parse(allocator, args.transfer_program);

        if transfer_program.curried_puzzle_hash() != args.transfer_program_hash.into() {
            return Err(DriverError::NonStandardLayer);
        }

        let Some(transfer_program) = T::parse_puzzle(allocator, transfer_program)? else {
            return Ok(None);
        };

        let Some(inner_puzzle) =
            I::parse_puzzle(allocator, Puzzle::parse(allocator, args.inner_puzzle))?
        else {
            return Ok(None);
        };

        Ok(Some(Self {
            metadata: args.metadata,
            transfer_program,
            inner_puzzle,
        }))
    }

    fn parse_solution(
        allocator: &Allocator,
        solution: NodePtr,
    ) -> Result<Self::Solution, DriverError> {
        let solution = ExigentMetadataLayerSolution::<NodePtr>::from_clvm(allocator, solution)?;
        Ok(ExigentMetadataLayerSolution::new(I::parse_solution(
            allocator,
            solution.inner_solution,
        )?))
    }

    fn construct_puzzle(&self, ctx: &mut SpendContext) -> Result<NodePtr, DriverError> {
        let transfer_program = self.transfer_program.construct_puzzle(ctx)?;
        let transfer_program_hash = ctx.tree_hash(transfer_program);
        let inner_puzzle = self.inner_puzzle.construct_puzzle(ctx)?;
        ctx.curry(ExigentMetadataLayerArgs::new(
            &self.metadata,
            transfer_program,
            transfer_program_hash.into(),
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
        ctx.alloc(&ExigentMetadataLayerSolution::new(inner_solution))
    }
}

impl<M, T, I> ToTreeHash for ExigentMetadataLayer<M, T, I>
where
    M: ToTreeHash,
    T: ToTreeHash,
    I: ToTreeHash,
{
    fn tree_hash(&self) -> TreeHash {
        ExigentMetadataLayerArgs::curry_tree_hash_from(
            self.metadata.tree_hash(),
            self.transfer_program.tree_hash(),
            self.inner_puzzle.tree_hash(),
        )
    }
}
