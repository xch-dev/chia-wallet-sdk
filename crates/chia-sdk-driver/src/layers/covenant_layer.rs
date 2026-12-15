use chia_protocol::Bytes32;
use chia_puzzles::{
    COVENANT_LAYER_HASH, EML_COVENANT_MORPHER_HASH, EML_TRANSFER_PROGRAM_COVENANT_ADAPTER_HASH,
    STD_PARENT_MORPHER_HASH,
};
use chia_sdk_types::{
    Mod,
    puzzles::{
        CovenantLayerArgs, CovenantLayerSolution, EmlCovenantMorpherArgs,
        EmlCovenantMorpherSelfArgs, EmlCovenantMorpherSolution,
        EmlTransferProgramCovenantAdapterArgs, StdParentMorpherArgs,
    },
};
use clvm_traits::FromClvm;
use clvm_utils::{CurriedProgram, ToTreeHash, TreeHash, tree_hash};
use clvmr::{Allocator, NodePtr};

use crate::{DriverError, Layer, Puzzle, SpendContext};

/// The covenant [`Layer`] proves that a coin descends from a coin with a specific puzzle hash, and
/// that every coin in between had the same covenant layer.
///
/// Each spend asserts the parent coin id from the lineage proof in the solution. With an
/// [`EveProof`](chia_puzzle_types::EveProof), the parent's puzzle hash must be the initial puzzle
/// hash. With a [`LineageProof`](chia_puzzle_types::LineageProof), the parent morpher recreates
/// the parent's puzzle hash from its inner puzzle hash. The inner puzzle's output isn't changed.
///
/// VCs use it (with an [`EmlCovenantMorpher`]) inside their transfer program, so that only coins
/// that descend from the VC's launch can use it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CovenantLayer<P, I> {
    /// The puzzle hash of the ancestor that this covenant is evidence of.
    pub initial_puzzle_hash: Bytes32,
    /// The parent morpher layer, such as [`StdParentMorpher`] or [`EmlCovenantMorpher`].
    pub parent_morpher: P,
    /// The inner puzzle layer.
    pub inner_puzzle: I,
}

impl<P, I> CovenantLayer<P, I> {
    /// Creates a [`CovenantLayer`] from its initial puzzle hash, parent morpher, and inner puzzle.
    pub fn new(initial_puzzle_hash: Bytes32, parent_morpher: P, inner_puzzle: I) -> Self {
        Self {
            initial_puzzle_hash,
            parent_morpher,
            inner_puzzle,
        }
    }
}

impl<P, I> Layer for CovenantLayer<P, I>
where
    P: Layer,
    I: Layer,
{
    type Solution = CovenantLayerSolution<P::Solution, I::Solution>;

    fn parse_puzzle(allocator: &Allocator, puzzle: Puzzle) -> Result<Option<Self>, DriverError> {
        let Some(puzzle) = puzzle.as_curried() else {
            return Ok(None);
        };

        if puzzle.mod_hash != COVENANT_LAYER_HASH.into() {
            return Ok(None);
        }

        let args = CovenantLayerArgs::<NodePtr, NodePtr>::from_clvm(allocator, puzzle.args)?;

        let Some(parent_morpher) =
            P::parse_puzzle(allocator, Puzzle::parse(allocator, args.parent_morpher))?
        else {
            return Ok(None);
        };

        let Some(inner_puzzle) =
            I::parse_puzzle(allocator, Puzzle::parse(allocator, args.inner_puzzle))?
        else {
            return Ok(None);
        };

        Ok(Some(Self {
            initial_puzzle_hash: args.initial_puzzle_hash,
            parent_morpher,
            inner_puzzle,
        }))
    }

    fn parse_solution(
        allocator: &Allocator,
        solution: NodePtr,
    ) -> Result<Self::Solution, DriverError> {
        let solution = CovenantLayerSolution::<NodePtr, NodePtr>::from_clvm(allocator, solution)?;
        Ok(CovenantLayerSolution::new(
            solution.lineage_proof,
            P::parse_solution(allocator, solution.morpher_solution)?,
            I::parse_solution(allocator, solution.inner_solution)?,
        ))
    }

    fn construct_puzzle(&self, ctx: &mut SpendContext) -> Result<NodePtr, DriverError> {
        let parent_morpher = self.parent_morpher.construct_puzzle(ctx)?;
        let inner_puzzle = self.inner_puzzle.construct_puzzle(ctx)?;
        ctx.curry(CovenantLayerArgs::new(
            self.initial_puzzle_hash,
            parent_morpher,
            inner_puzzle,
        ))
    }

    fn construct_solution(
        &self,
        ctx: &mut SpendContext,
        solution: Self::Solution,
    ) -> Result<NodePtr, DriverError> {
        let morpher_solution = self
            .parent_morpher
            .construct_solution(ctx, solution.morpher_solution)?;
        let inner_solution = self
            .inner_puzzle
            .construct_solution(ctx, solution.inner_solution)?;
        ctx.alloc(&CovenantLayerSolution::new(
            solution.lineage_proof,
            morpher_solution,
            inner_solution,
        ))
    }
}

impl<P, I> ToTreeHash for CovenantLayer<P, I>
where
    P: ToTreeHash,
    I: ToTreeHash,
{
    fn tree_hash(&self) -> TreeHash {
        CovenantLayerArgs::new(
            self.initial_puzzle_hash,
            self.parent_morpher.tree_hash(),
            self.inner_puzzle.tree_hash(),
        )
        .curry_tree_hash()
    }
}

/// The standard parent morpher for a [`CovenantLayer`], which recreates the parent's puzzle hash
/// as the same covenant layer (with this morpher) around the parent's inner puzzle hash.
///
/// This is used when the covenant layer is the outermost layer of the coin. It doesn't need a
/// solution.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StdParentMorpher {
    /// The initial puzzle hash of the covenant layer.
    pub initial_puzzle_hash: Bytes32,
}

impl StdParentMorpher {
    /// Creates a [`StdParentMorpher`] for a covenant with the given initial puzzle hash.
    pub fn new(initial_puzzle_hash: Bytes32) -> Self {
        Self {
            initial_puzzle_hash,
        }
    }
}

impl Layer for StdParentMorpher {
    type Solution = ();

    fn parse_puzzle(allocator: &Allocator, puzzle: Puzzle) -> Result<Option<Self>, DriverError> {
        let Some(puzzle) = puzzle.as_curried() else {
            return Ok(None);
        };

        if puzzle.mod_hash != STD_PARENT_MORPHER_HASH.into() {
            return Ok(None);
        }

        let args = StdParentMorpherArgs::from_clvm(allocator, puzzle.args)?;

        if args.mod_hash != STD_PARENT_MORPHER_HASH.into()
            || args.covenant_mod_hash != COVENANT_LAYER_HASH.into()
        {
            return Err(DriverError::InvalidModHash);
        }

        Ok(Some(Self {
            initial_puzzle_hash: args.covenant_initial_puzzle_hash,
        }))
    }

    fn parse_solution(
        allocator: &Allocator,
        solution: NodePtr,
    ) -> Result<Self::Solution, DriverError> {
        Ok(<()>::from_clvm(allocator, solution)?)
    }

    fn construct_puzzle(&self, ctx: &mut SpendContext) -> Result<NodePtr, DriverError> {
        ctx.curry(StdParentMorpherArgs::new(self.initial_puzzle_hash))
    }

    fn construct_solution(
        &self,
        ctx: &mut SpendContext,
        solution: Self::Solution,
    ) -> Result<NodePtr, DriverError> {
        ctx.alloc(&solution)
    }
}

impl ToTreeHash for StdParentMorpher {
    fn tree_hash(&self) -> TreeHash {
        StdParentMorpherArgs::new(self.initial_puzzle_hash).curry_tree_hash()
    }
}

/// The parent morpher of the [`CovenantLayer`] in a VC's transfer program.
///
/// It recreates the parent VC's full puzzle hash (singleton layer, exigent metadata layer, and
/// transfer program) from the parent's inner puzzle hash (its revocation layer), the tree hash of
/// the parent's metadata, and the launcher id. The last two are passed in the
/// [`EmlCovenantMorpherSolution`].
///
/// The puzzle is curried twice, first with [`EmlCovenantMorpherArgs`] and then with its own hash
/// ([`EmlCovenantMorpherSelfArgs`]). Parsing only succeeds if every curried argument except the
/// transfer program hash has its standard value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EmlCovenantMorpher {
    /// The tree hash of the transfer program inside the covenant layer.
    pub transfer_program_hash: Bytes32,
}

impl EmlCovenantMorpher {
    /// Creates an [`EmlCovenantMorpher`] for the given transfer program hash.
    pub fn new(transfer_program_hash: Bytes32) -> Self {
        Self {
            transfer_program_hash,
        }
    }
}

impl Layer for EmlCovenantMorpher {
    type Solution = EmlCovenantMorpherSolution;

    fn parse_puzzle(allocator: &Allocator, puzzle: Puzzle) -> Result<Option<Self>, DriverError> {
        let Ok(outer) = CurriedProgram::<NodePtr, EmlCovenantMorpherSelfArgs>::from_clvm(
            allocator,
            puzzle.ptr(),
        ) else {
            return Ok(None);
        };

        let Some(inner) = Puzzle::parse(allocator, outer.program).as_curried() else {
            return Ok(None);
        };

        if inner.mod_hash != EML_COVENANT_MORPHER_HASH.into() {
            return Ok(None);
        }

        let Ok(args) = EmlCovenantMorpherArgs::from_clvm(allocator, inner.args) else {
            return Ok(None);
        };

        if args != EmlCovenantMorpherArgs::new(args.transfer_program_hash)
            || outer.args.self_hash != tree_hash(allocator, outer.program).into()
        {
            return Ok(None);
        }

        Ok(Some(Self {
            transfer_program_hash: args.transfer_program_hash,
        }))
    }

    fn parse_solution(
        allocator: &Allocator,
        solution: NodePtr,
    ) -> Result<Self::Solution, DriverError> {
        Ok(EmlCovenantMorpherSolution::from_clvm(allocator, solution)?)
    }

    fn construct_puzzle(&self, ctx: &mut SpendContext) -> Result<NodePtr, DriverError> {
        let args = EmlCovenantMorpherArgs::new(self.transfer_program_hash);
        let self_hash = args.curry_tree_hash();
        let program = ctx.curry(args)?;
        ctx.alloc(&CurriedProgram {
            program,
            args: EmlCovenantMorpherSelfArgs::new(self_hash.into()),
        })
    }

    fn construct_solution(
        &self,
        ctx: &mut SpendContext,
        solution: Self::Solution,
    ) -> Result<NodePtr, DriverError> {
        ctx.alloc(&solution)
    }
}

impl ToTreeHash for EmlCovenantMorpher {
    fn tree_hash(&self) -> TreeHash {
        EmlCovenantMorpherArgs::new(self.transfer_program_hash).morpher_hash()
    }
}

/// Adapts a [`CovenantLayer`] to be used as the transfer program of an
/// [`ExigentMetadataLayer`](crate::ExigentMetadataLayer).
///
/// The covenant layer prepends an `ASSERT_MY_PARENT_ID` condition to its inner puzzle's output, so
/// this moves it into the list of conditions returned by the transfer program. The exigent metadata
/// layer runs it with `(METADATA conditions (lineage_proof morpher_solution inner_solution))`, so
/// its [`Layer::Solution`] is left as a [`NodePtr`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TransferProgramCovenantAdapter<C> {
    /// The covenant layer that's being adapted.
    pub covenant_layer: C,
}

impl<C> TransferProgramCovenantAdapter<C> {
    /// Creates a [`TransferProgramCovenantAdapter`] around the covenant layer.
    pub fn new(covenant_layer: C) -> Self {
        Self { covenant_layer }
    }
}

impl<C> Layer for TransferProgramCovenantAdapter<C>
where
    C: Layer,
{
    type Solution = NodePtr;

    fn parse_puzzle(allocator: &Allocator, puzzle: Puzzle) -> Result<Option<Self>, DriverError> {
        let Some(puzzle) = puzzle.as_curried() else {
            return Ok(None);
        };

        if puzzle.mod_hash != EML_TRANSFER_PROGRAM_COVENANT_ADAPTER_HASH.into() {
            return Ok(None);
        }

        let args =
            EmlTransferProgramCovenantAdapterArgs::<NodePtr>::from_clvm(allocator, puzzle.args)?;

        let Some(covenant_layer) =
            C::parse_puzzle(allocator, Puzzle::parse(allocator, args.covenant_layer))?
        else {
            return Ok(None);
        };

        Ok(Some(Self { covenant_layer }))
    }

    fn parse_solution(
        _allocator: &Allocator,
        solution: NodePtr,
    ) -> Result<Self::Solution, DriverError> {
        Ok(solution)
    }

    fn construct_puzzle(&self, ctx: &mut SpendContext) -> Result<NodePtr, DriverError> {
        let covenant_layer = self.covenant_layer.construct_puzzle(ctx)?;
        ctx.curry(EmlTransferProgramCovenantAdapterArgs::new(covenant_layer))
    }

    fn construct_solution(
        &self,
        _ctx: &mut SpendContext,
        solution: Self::Solution,
    ) -> Result<NodePtr, DriverError> {
        Ok(solution)
    }
}

impl<C> ToTreeHash for TransferProgramCovenantAdapter<C>
where
    C: ToTreeHash,
{
    fn tree_hash(&self) -> TreeHash {
        EmlTransferProgramCovenantAdapterArgs::new(self.covenant_layer.tree_hash())
            .curry_tree_hash()
    }
}
