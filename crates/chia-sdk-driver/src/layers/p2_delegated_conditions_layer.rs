use chia_bls::PublicKey;
use chia_puzzles::P2_DELEGATED_CONDITIONS_HASH;
use chia_sdk_types::{
    Mod,
    puzzles::{P2DelegatedConditionsArgs, P2DelegatedConditionsSolution},
};
use clvm_traits::FromClvm;
use clvm_utils::{ToTreeHash, TreeHash};
use clvmr::{Allocator, NodePtr};

use crate::{CostBudget, DriverError, Layer, Puzzle, SpendContext};

/// The p2 delegated conditions [`Layer`] allows a certain key to spend the coin.
/// To do so, a list of conditions is passed in the solution, and their tree hash must be signed
/// by the key with `AGG_SIG_ME`.
/// Typically, the [`StandardLayer`](crate::StandardLayer) is used instead, since it adds more flexibility.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct P2DelegatedConditionsLayer {
    /// The public key that has the ability to spend the coin.
    pub public_key: PublicKey,
}

impl P2DelegatedConditionsLayer {
    /// Creates a [`P2DelegatedConditionsLayer`] for the public key.
    pub fn new(public_key: PublicKey) -> Self {
        Self { public_key }
    }
}

impl Layer for P2DelegatedConditionsLayer {
    type Solution = P2DelegatedConditionsSolution;

    fn construct_puzzle(&self, ctx: &mut SpendContext) -> Result<NodePtr, DriverError> {
        ctx.curry(P2DelegatedConditionsArgs::new(self.public_key))
    }

    fn construct_solution(
        &self,
        ctx: &mut SpendContext,
        solution: Self::Solution,
    ) -> Result<NodePtr, DriverError> {
        ctx.alloc(&solution)
    }

    fn parse_puzzle(allocator: &Allocator, puzzle: Puzzle) -> Result<Option<Self>, DriverError> {
        let Some(puzzle) = puzzle.as_curried() else {
            return Ok(None);
        };

        if puzzle.mod_hash != P2_DELEGATED_CONDITIONS_HASH.into() {
            return Ok(None);
        }

        let args = P2DelegatedConditionsArgs::from_clvm(allocator, puzzle.args)?;

        Ok(Some(Self {
            public_key: args.public_key,
        }))
    }

    fn parse_solution(
        allocator: &Allocator,
        solution: NodePtr,
    ) -> Result<Self::Solution, DriverError> {
        let (conditions, _) = <(NodePtr, NodePtr)>::from_clvm(allocator, solution)?;
        CostBudget::for_runs(1).charge_conditions(allocator, conditions)?;

        Ok(P2DelegatedConditionsSolution::from_clvm(
            allocator, solution,
        )?)
    }
}

impl ToTreeHash for P2DelegatedConditionsLayer {
    fn tree_hash(&self) -> TreeHash {
        P2DelegatedConditionsArgs::new(self.public_key).curry_tree_hash()
    }
}
