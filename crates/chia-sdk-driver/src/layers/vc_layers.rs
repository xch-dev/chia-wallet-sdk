use chia_protocol::Bytes32;
use chia_puzzles::{EML_UPDATE_METADATA_WITH_DID_HASH, STANDARD_VC_REVOCATION_PUZZLE_HASH};
use chia_sdk_types::{
    Mod,
    puzzles::{
        EmlUpdateMetadataWithDidArgs, StandardVcRevocationPuzzleArgs,
        StandardVcRevocationPuzzleSolution,
    },
};
use clvm_traits::FromClvm;
use clvm_utils::{ToTreeHash, TreeHash};
use clvmr::{Allocator, NodePtr};

use crate::{DriverError, Layer, Puzzle, SpendContext};

/// The transfer program that lets a DID update the metadata of an
/// [`ExigentMetadataLayer`](crate::ExigentMetadataLayer). It's the transfer program of every VC,
/// wrapped in a [`CovenantLayer`](crate::CovenantLayer).
///
/// See [`EmlUpdateMetadataWithDidArgs`] for how it behaves. It's run by the exigent metadata layer
/// rather than spent directly, so its [`Layer::Solution`] is left as a [`NodePtr`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DidTransferProgram {
    /// The mod hash of the singleton top layer, used to calculate the provider DID's puzzle hash.
    pub singleton_mod_hash: Bytes32,
    /// The puzzle hash of the singleton launcher, used to calculate the provider DID's puzzle
    /// hash.
    pub singleton_launcher_hash: Bytes32,
}

impl DidTransferProgram {
    /// Creates a [`DidTransferProgram`] with the standard singleton hashes.
    pub fn new() -> Self {
        let args = EmlUpdateMetadataWithDidArgs::new();
        Self {
            singleton_mod_hash: args.singleton_mod_hash,
            singleton_launcher_hash: args.singleton_launcher_hash,
        }
    }

    /// Returns `true` if the singleton hashes are the standard ones, which is required for VCs.
    pub fn is_standard(&self) -> bool {
        *self == Self::new()
    }

    fn args(&self) -> EmlUpdateMetadataWithDidArgs {
        EmlUpdateMetadataWithDidArgs {
            singleton_mod_hash: self.singleton_mod_hash,
            singleton_launcher_hash: self.singleton_launcher_hash,
        }
    }
}

impl Default for DidTransferProgram {
    fn default() -> Self {
        Self::new()
    }
}

impl Layer for DidTransferProgram {
    type Solution = NodePtr;

    fn parse_puzzle(allocator: &Allocator, puzzle: Puzzle) -> Result<Option<Self>, DriverError> {
        let Some(puzzle) = puzzle.as_curried() else {
            return Ok(None);
        };

        if puzzle.mod_hash != EML_UPDATE_METADATA_WITH_DID_HASH.into() {
            return Ok(None);
        }

        let args = EmlUpdateMetadataWithDidArgs::from_clvm(allocator, puzzle.args)?;

        Ok(Some(Self {
            singleton_mod_hash: args.singleton_mod_hash,
            singleton_launcher_hash: args.singleton_launcher_hash,
        }))
    }

    fn parse_solution(
        _allocator: &Allocator,
        solution: NodePtr,
    ) -> Result<Self::Solution, DriverError> {
        Ok(solution)
    }

    fn construct_puzzle(&self, ctx: &mut SpendContext) -> Result<NodePtr, DriverError> {
        ctx.curry(self.args())
    }

    fn construct_solution(
        &self,
        _ctx: &mut SpendContext,
        solution: Self::Solution,
    ) -> Result<NodePtr, DriverError> {
        Ok(solution)
    }
}

impl ToTreeHash for DidTransferProgram {
    fn tree_hash(&self) -> TreeHash {
        self.args().curry_tree_hash()
    }
}

/// The standard brick puzzle, which is the hidden puzzle of a VC's
/// [`RevocationLayer`](crate::RevocationLayer). It lets the provider DID revoke the VC.
///
/// See [`StandardVcRevocationPuzzleArgs`] for how it behaves. Parsing only succeeds if the
/// curried arguments are the standard ones.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct StandardBrickPuzzle;

impl StandardBrickPuzzle {
    /// Creates a [`StandardBrickPuzzle`].
    pub fn new() -> Self {
        Self
    }
}

impl Layer for StandardBrickPuzzle {
    type Solution = StandardVcRevocationPuzzleSolution;

    fn parse_puzzle(allocator: &Allocator, puzzle: Puzzle) -> Result<Option<Self>, DriverError> {
        let Some(puzzle) = puzzle.as_curried() else {
            return Ok(None);
        };

        if puzzle.mod_hash != STANDARD_VC_REVOCATION_PUZZLE_HASH.into() {
            return Ok(None);
        }

        let Ok(args) = StandardVcRevocationPuzzleArgs::from_clvm(allocator, puzzle.args) else {
            return Ok(None);
        };

        if args != StandardVcRevocationPuzzleArgs::new() {
            return Ok(None);
        }

        Ok(Some(Self))
    }

    fn parse_solution(
        allocator: &Allocator,
        solution: NodePtr,
    ) -> Result<Self::Solution, DriverError> {
        Ok(StandardVcRevocationPuzzleSolution::from_clvm(
            allocator, solution,
        )?)
    }

    fn construct_puzzle(&self, ctx: &mut SpendContext) -> Result<NodePtr, DriverError> {
        ctx.curry(StandardVcRevocationPuzzleArgs::new())
    }

    fn construct_solution(
        &self,
        ctx: &mut SpendContext,
        solution: Self::Solution,
    ) -> Result<NodePtr, DriverError> {
        ctx.alloc(&solution)
    }
}

impl ToTreeHash for StandardBrickPuzzle {
    fn tree_hash(&self) -> TreeHash {
        StandardVcRevocationPuzzleArgs::new().curry_tree_hash()
    }
}
