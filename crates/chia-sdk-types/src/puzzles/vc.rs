//! The puzzles used by verifiable credentials (VCs).
//!
//! A VC is a singleton whose inner puzzle is an [`ExigentMetadataLayerArgs`] (EML). The metadata
//! of the EML is `(proof_provider . proof_hash)`, where the proof provider is the launcher id of
//! the DID that can update the proofs, and the proof hash is the tree hash of the proofs it
//! attests to. The EML's transfer program is the [`EmlUpdateMetadataWithDidArgs`] program,
//! wrapped in a [`CovenantLayerArgs`] (with an [`EmlCovenantMorpherArgs`] parent morpher) and
//! adapted to the EML by an [`EmlTransferProgramCovenantAdapterArgs`]. The EML's inner puzzle is a
//! [`RevocationArgs`](super::RevocationArgs) layer, whose hidden puzzle is the
//! [`StandardVcRevocationPuzzleArgs`] (also known as the standard brick puzzle) and whose inner
//! puzzle is the owner's p2 puzzle.
//!
//! The full puzzle stack is:
//!
//! ```text
//! singleton top layer
//! └── exigent metadata layer (metadata = (proof_provider . proof_hash))
//!     ├── transfer program: covenant adapter
//!     │   └── covenant layer (initial puzzle hash = eve singleton puzzle hash)
//!     │       ├── parent morpher: EML covenant morpher
//!     │       └── inner puzzle: update metadata with DID transfer program
//!     └── inner puzzle: revocation layer
//!         ├── hidden puzzle: standard VC revocation (brick) puzzle
//!         └── inner puzzle: p2 puzzle
//! ```

use std::borrow::Cow;

use chia_protocol::Bytes32;
use chia_puzzle_types::Proof;
use chia_puzzles::{
    ACS_TRANSFER_PROGRAM, ACS_TRANSFER_PROGRAM_HASH, COVENANT_LAYER, COVENANT_LAYER_HASH,
    EML_COVENANT_MORPHER, EML_COVENANT_MORPHER_HASH, EML_TRANSFER_PROGRAM_COVENANT_ADAPTER,
    EML_TRANSFER_PROGRAM_COVENANT_ADAPTER_HASH, EML_UPDATE_METADATA_WITH_DID,
    EML_UPDATE_METADATA_WITH_DID_HASH, EXIGENT_METADATA_LAYER, EXIGENT_METADATA_LAYER_HASH,
    P2_ANNOUNCED_DELEGATED_PUZZLE, P2_ANNOUNCED_DELEGATED_PUZZLE_HASH, REVOCATION_LAYER_HASH,
    SINGLETON_LAUNCHER_HASH, SINGLETON_TOP_LAYER_V1_1_HASH, STANDARD_VC_REVOCATION_PUZZLE,
    STANDARD_VC_REVOCATION_PUZZLE_HASH, STD_PARENT_MORPHER, STD_PARENT_MORPHER_HASH,
};
use clvm_traits::{FromClvm, ToClvm, apply_constants};
use clvm_utils::{CurriedProgram, TreeHash, TreeHasher, tree_hash_atom};
use hex_literal::hex;

use crate::Mod;

/// The opcode of the "magic" condition that tells an [`ExigentMetadataLayerArgs`] to run its
/// transfer program. See [`VcMagicCondition`].
pub const EXIGENT_METADATA_MAGIC_OPCODE: i8 = -10;

/// The serialized CLVM bytecode of the transfer program used while a VC is being launched.
///
/// Its source is `(mod (_ _ (provider tp)) (list (c provider ()) tp ()))`. It sets the metadata of
/// the [`ExigentMetadataLayerArgs`] to `(provider . ())` and the transfer program hash to `tp`,
/// which is how the eve VC is turned into a real VC.
pub const GUARANTEED_NIL_TRANSFER_PROGRAM: [u8; 23] =
    hex!("ff04ffff04ff13ff8080ffff04ff2bffff01ff80808080");

/// The tree hash of [`GUARANTEED_NIL_TRANSFER_PROGRAM`].
pub const GUARANTEED_NIL_TRANSFER_PROGRAM_HASH: TreeHash = TreeHash::new(hex!(
    "a8bd2fd3220e462b6914ec860f3454cb21df9313cf0d5897343d97bb381ce8ed"
));

/// The tree hash of the standard brick puzzle ([`StandardVcRevocationPuzzleArgs`] with its
/// default curried arguments), which is the hidden puzzle of every VC's revocation layer.
pub const STANDARD_BRICK_PUZZLE_HASH: TreeHash = TreeHash::new(hex!(
    "ae616e8425823c1267d088f82145c3107283379598c75723b55fa15daed2c89a"
));

/// The tree hash of the standard VC transfer program ([`EmlUpdateMetadataWithDidArgs`] with its
/// default curried arguments).
pub const EML_DID_TRANSFER_PROGRAM_HASH: TreeHash = TreeHash::new(hex!(
    "53f87e8879fd7b0accd777ffe724b47373993c03d1814958211ecae6c69e6ec5"
));

/// Curried arguments for the exigent metadata layer (EML).
///
/// The EML is similar to the NFT ownership layer. It holds a piece of metadata, and when the inner
/// puzzle outputs a magic condition (opcode `-10`, see [`VcMagicCondition`]), it runs the transfer
/// program with `(METADATA conditions . rest_of_magic_condition)`. The transfer program returns
/// `(new_metadata new_transfer_program_hash extra_conditions)`, and the EML wraps the odd
/// `CREATE_COIN` output by the inner puzzle with the new metadata and transfer program (or the
/// current one, if the new transfer program hash is nil). The magic condition is required on every
/// spend.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ToClvm, FromClvm)]
#[clvm(curry)]
pub struct ExigentMetadataLayerArgs<M, T, I> {
    /// The mod hash of the exigent metadata layer.
    pub mod_hash: Bytes32,
    /// The metadata, which is passed to the transfer program.
    pub metadata: M,
    /// The transfer program, which can update the metadata and itself.
    pub transfer_program: T,
    /// The tree hash of the transfer program.
    pub transfer_program_hash: Bytes32,
    /// The inner puzzle.
    pub inner_puzzle: I,
}

impl<M, T, I> ExigentMetadataLayerArgs<M, T, I> {
    /// Creates new [`ExigentMetadataLayerArgs`], using the standard mod hash.
    pub fn new(
        metadata: M,
        transfer_program: T,
        transfer_program_hash: Bytes32,
        inner_puzzle: I,
    ) -> Self {
        Self {
            mod_hash: EXIGENT_METADATA_LAYER_HASH.into(),
            metadata,
            transfer_program,
            transfer_program_hash,
            inner_puzzle,
        }
    }
}

impl ExigentMetadataLayerArgs<TreeHash, TreeHash, TreeHash> {
    /// Calculates the puzzle hash of an exigent metadata layer from the hashes of its parts.
    pub fn curry_tree_hash_from(
        metadata_hash: TreeHash,
        transfer_program_hash: TreeHash,
        inner_puzzle_hash: TreeHash,
    ) -> TreeHash {
        Self::new(
            metadata_hash,
            transfer_program_hash,
            transfer_program_hash.into(),
            inner_puzzle_hash,
        )
        .curry_tree_hash()
    }
}

impl<M, T, I> Mod for ExigentMetadataLayerArgs<M, T, I> {
    fn mod_reveal() -> Cow<'static, [u8]> {
        Cow::Borrowed(&EXIGENT_METADATA_LAYER)
    }

    fn mod_hash() -> TreeHash {
        TreeHash::new(EXIGENT_METADATA_LAYER_HASH)
    }
}

/// The solution for the exigent metadata layer. See [`ExigentMetadataLayerArgs`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, ToClvm, FromClvm)]
#[clvm(list)]
pub struct ExigentMetadataLayerSolution<I> {
    /// The solution to the inner puzzle.
    pub inner_solution: I,
}

impl<I> ExigentMetadataLayerSolution<I> {
    /// Creates a new [`ExigentMetadataLayerSolution`] from the inner solution.
    pub fn new(inner_solution: I) -> Self {
        Self { inner_solution }
    }
}

/// Curried arguments for the covenant layer.
///
/// The covenant layer proves that a coin descends from a coin with `initial_puzzle_hash`, and that
/// every coin in between had the covenant layer in it. When spent, it asserts its parent coin id
/// using the lineage proof in the solution. If the lineage proof has two elements (an eve proof),
/// the parent must have had the initial puzzle hash. Otherwise, the parent's inner puzzle hash is
/// wrapped by the parent morpher, which must recreate the parent's full puzzle hash with this
/// covenant layer inside of it. The inner puzzle's output is returned unchanged.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ToClvm, FromClvm)]
#[clvm(curry)]
pub struct CovenantLayerArgs<P, I> {
    /// The puzzle hash of the ancestor that this covenant is evidence of.
    pub initial_puzzle_hash: Bytes32,
    /// The program that wraps a parent's inner puzzle hash to recreate its full puzzle hash.
    pub parent_morpher: P,
    /// The inner puzzle.
    pub inner_puzzle: I,
}

impl<P, I> CovenantLayerArgs<P, I> {
    /// Creates new [`CovenantLayerArgs`].
    pub fn new(initial_puzzle_hash: Bytes32, parent_morpher: P, inner_puzzle: I) -> Self {
        Self {
            initial_puzzle_hash,
            parent_morpher,
            inner_puzzle,
        }
    }
}

impl<P, I> Mod for CovenantLayerArgs<P, I> {
    fn mod_reveal() -> Cow<'static, [u8]> {
        Cow::Borrowed(&COVENANT_LAYER)
    }

    fn mod_hash() -> TreeHash {
        TreeHash::new(COVENANT_LAYER_HASH)
    }
}

/// The solution for the covenant layer. See [`CovenantLayerArgs`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, ToClvm, FromClvm)]
#[clvm(list)]
pub struct CovenantLayerSolution<M, I> {
    /// The proof of the parent coin. An [`EveProof`](chia_puzzle_types::EveProof) is used when the
    /// parent has the initial puzzle hash, and a [`LineageProof`](chia_puzzle_types::LineageProof)
    /// (whose inner puzzle hash is passed to the parent morpher) otherwise.
    pub lineage_proof: Proof,
    /// The solution to the parent morpher, which is only used with a lineage proof.
    pub morpher_solution: M,
    /// The solution to the inner puzzle.
    pub inner_solution: I,
}

impl<M, I> CovenantLayerSolution<M, I> {
    /// Creates a new [`CovenantLayerSolution`].
    pub fn new(lineage_proof: Proof, morpher_solution: M, inner_solution: I) -> Self {
        Self {
            lineage_proof,
            morpher_solution,
            inner_solution,
        }
    }
}

/// Curried arguments for the standard covenant parent morpher.
///
/// It recreates the parent's puzzle hash as a [`CovenantLayerArgs`] with this same morpher and the
/// same initial puzzle hash around the parent's inner puzzle hash. The morpher's solution is the
/// parent's inner puzzle hash, which is passed in by the covenant layer, so it needs no extra
/// solution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ToClvm, FromClvm)]
#[clvm(curry)]
pub struct StdParentMorpherArgs {
    /// The mod hash of the standard parent morpher.
    pub mod_hash: Bytes32,
    /// The mod hash of the covenant layer.
    pub covenant_mod_hash: Bytes32,
    /// The initial puzzle hash of the covenant layer.
    pub covenant_initial_puzzle_hash: Bytes32,
}

impl StdParentMorpherArgs {
    /// Creates new [`StdParentMorpherArgs`] for a covenant with the given initial puzzle hash.
    pub fn new(covenant_initial_puzzle_hash: Bytes32) -> Self {
        Self {
            mod_hash: STD_PARENT_MORPHER_HASH.into(),
            covenant_mod_hash: COVENANT_LAYER_HASH.into(),
            covenant_initial_puzzle_hash,
        }
    }
}

impl Mod for StdParentMorpherArgs {
    fn mod_reveal() -> Cow<'static, [u8]> {
        Cow::Borrowed(&STD_PARENT_MORPHER)
    }

    fn mod_hash() -> TreeHash {
        TreeHash::new(STD_PARENT_MORPHER_HASH)
    }
}

/// The first set of curried arguments for the EML covenant morpher, which is the parent morpher
/// used by the covenant layer in a VC's transfer program.
///
/// The morpher recreates the parent VC's full puzzle hash (singleton, exigent metadata layer, and
/// transfer program) from the parent's inner puzzle hash, the tree hash of the parent's metadata,
/// and the launcher id. It's curried twice: first with these arguments, and then with
/// [`EmlCovenantMorpherSelfArgs`], which contains the tree hash of the first curry. Use
/// [`EmlCovenantMorpherArgs::morpher_hash`] to calculate the final hash.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ToClvm, FromClvm)]
#[clvm(curry)]
pub struct EmlCovenantMorpherArgs {
    /// The mod hash of the covenant layer.
    pub covenant_mod_hash: Bytes32,
    /// The mod hash of the exigent metadata layer.
    pub eml_mod_hash: Bytes32,
    /// The mod hash of the transfer program covenant adapter.
    pub adapter_mod_hash: Bytes32,
    /// The mod hash of the singleton top layer.
    pub singleton_mod_hash: Bytes32,
    /// The tree hash of the singleton launcher's puzzle hash (as an atom).
    pub singleton_launcher_hash_hash: Bytes32,
    /// The tree hash of the transfer program inside the covenant layer.
    pub transfer_program_hash: Bytes32,
}

impl EmlCovenantMorpherArgs {
    /// Creates new [`EmlCovenantMorpherArgs`] for the given transfer program hash, using the
    /// standard mod hashes.
    pub fn new(transfer_program_hash: Bytes32) -> Self {
        Self {
            covenant_mod_hash: COVENANT_LAYER_HASH.into(),
            eml_mod_hash: EXIGENT_METADATA_LAYER_HASH.into(),
            adapter_mod_hash: EML_TRANSFER_PROGRAM_COVENANT_ADAPTER_HASH.into(),
            singleton_mod_hash: SINGLETON_TOP_LAYER_V1_1_HASH.into(),
            singleton_launcher_hash_hash: tree_hash_atom(&SINGLETON_LAUNCHER_HASH).into(),
            transfer_program_hash,
        }
    }

    /// Calculates the tree hash of the fully curried morpher, including the
    /// [`EmlCovenantMorpherSelfArgs`].
    pub fn morpher_hash(&self) -> TreeHash {
        let self_hash = self.curry_tree_hash();
        CurriedProgram {
            program: self_hash,
            args: EmlCovenantMorpherSelfArgs::new(self_hash.into()),
        }
        .to_clvm(&mut TreeHasher)
        .unwrap()
    }
}

impl Mod for EmlCovenantMorpherArgs {
    fn mod_reveal() -> Cow<'static, [u8]> {
        Cow::Borrowed(&EML_COVENANT_MORPHER)
    }

    fn mod_hash() -> TreeHash {
        TreeHash::new(EML_COVENANT_MORPHER_HASH)
    }
}

/// The second set of curried arguments for the EML covenant morpher. See
/// [`EmlCovenantMorpherArgs`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, ToClvm, FromClvm)]
#[clvm(curry)]
pub struct EmlCovenantMorpherSelfArgs {
    /// The tree hash of the EML covenant morpher curried with [`EmlCovenantMorpherArgs`].
    pub self_hash: Bytes32,
}

impl EmlCovenantMorpherSelfArgs {
    /// Creates new [`EmlCovenantMorpherSelfArgs`].
    pub fn new(self_hash: Bytes32) -> Self {
        Self { self_hash }
    }
}

/// The solution for the EML covenant morpher. See [`EmlCovenantMorpherArgs`].
///
/// The covenant layer prepends its initial puzzle hash and the parent's inner puzzle hash.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ToClvm, FromClvm)]
#[clvm(list)]
pub struct EmlCovenantMorpherSolution {
    /// The tree hash of the parent's metadata. This is [`None`] when the parent was the eve VC, in
    /// which case the morpher isn't run.
    pub parent_metadata_hash: Option<Bytes32>,
    /// The launcher id of the singleton.
    pub launcher_id: Bytes32,
}

impl EmlCovenantMorpherSolution {
    /// Creates a new [`EmlCovenantMorpherSolution`].
    pub fn new(parent_metadata_hash: Option<Bytes32>, launcher_id: Bytes32) -> Self {
        Self {
            parent_metadata_hash,
            launcher_id,
        }
    }
}

/// Curried arguments for the transfer program covenant adapter.
///
/// The exigent metadata layer expects its transfer program to return
/// `(new_metadata new_transfer_program_hash conditions)`, but a [`CovenantLayerArgs`] prepends an
/// `ASSERT_MY_PARENT_ID` condition to its inner puzzle's output. This adapter runs the covenant
/// layer with `(lineage_proof morpher_solution (METADATA conditions inner_solution))` and moves the
/// parent assertion into the conditions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ToClvm, FromClvm)]
#[clvm(curry)]
pub struct EmlTransferProgramCovenantAdapterArgs<C> {
    /// The covenant layer that wraps the transfer program.
    pub covenant_layer: C,
}

impl<C> EmlTransferProgramCovenantAdapterArgs<C> {
    /// Creates new [`EmlTransferProgramCovenantAdapterArgs`].
    pub fn new(covenant_layer: C) -> Self {
        Self { covenant_layer }
    }
}

impl<C> Mod for EmlTransferProgramCovenantAdapterArgs<C> {
    fn mod_reveal() -> Cow<'static, [u8]> {
        Cow::Borrowed(&EML_TRANSFER_PROGRAM_COVENANT_ADAPTER)
    }

    fn mod_hash() -> TreeHash {
        TreeHash::new(EML_TRANSFER_PROGRAM_COVENANT_ADAPTER_HASH)
    }
}

/// Curried arguments for the transfer program that lets a DID update the metadata of an exigent
/// metadata layer. This is the transfer program of every VC.
///
/// The metadata is `(provider_id . metadata)`, where the provider id is the launcher id of a DID.
/// Its solution (the last element of the magic condition) determines what happens:
///
/// - If it's a list ([`EmlUpdateMetadataWithDidSolution`]), the metadata becomes
///   `(provider_id . new_metadata)` (or nil, if the new metadata is nil) and the transfer program
///   hash becomes `new_transfer_program_hash`. The coin asserts its own coin id and a puzzle
///   announcement from the provider DID of `sha256(my_coin_id + sha256tree(new_metadata) +
///   new_transfer_program_hash)`.
/// - If it's a non-nil atom, the metadata is cleared and the atom becomes the new transfer program
///   hash. This lets the owner revoke the credential.
/// - If it's nil, nothing changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ToClvm, FromClvm)]
#[clvm(curry)]
pub struct EmlUpdateMetadataWithDidArgs {
    /// The mod hash of the singleton top layer.
    pub singleton_mod_hash: Bytes32,
    /// The puzzle hash of the singleton launcher.
    pub singleton_launcher_hash: Bytes32,
}

impl EmlUpdateMetadataWithDidArgs {
    /// Creates new [`EmlUpdateMetadataWithDidArgs`] with the standard singleton hashes.
    pub fn new() -> Self {
        Self {
            singleton_mod_hash: SINGLETON_TOP_LAYER_V1_1_HASH.into(),
            singleton_launcher_hash: SINGLETON_LAUNCHER_HASH.into(),
        }
    }
}

impl Default for EmlUpdateMetadataWithDidArgs {
    fn default() -> Self {
        Self::new()
    }
}

impl Mod for EmlUpdateMetadataWithDidArgs {
    fn mod_reveal() -> Cow<'static, [u8]> {
        Cow::Borrowed(&EML_UPDATE_METADATA_WITH_DID)
    }

    fn mod_hash() -> TreeHash {
        TreeHash::new(EML_UPDATE_METADATA_WITH_DID_HASH)
    }
}

/// The solution that lets a DID update the metadata. See [`EmlUpdateMetadataWithDidArgs`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, ToClvm, FromClvm)]
#[clvm(list)]
pub struct EmlUpdateMetadataWithDidSolution<M> {
    /// The inner puzzle hash of the provider DID, which must create the puzzle announcement.
    pub provider_inner_puzzle_hash: Bytes32,
    /// The coin id of the coin being spent.
    pub my_coin_id: Bytes32,
    /// The new metadata, which for VCs is the new proof hash.
    pub new_metadata: M,
    /// The new transfer program hash, or [`None`] to keep the current one.
    pub new_transfer_program_hash: Option<Bytes32>,
}

impl<M> EmlUpdateMetadataWithDidSolution<M> {
    /// Creates a new [`EmlUpdateMetadataWithDidSolution`].
    pub fn new(
        provider_inner_puzzle_hash: Bytes32,
        my_coin_id: Bytes32,
        new_metadata: M,
        new_transfer_program_hash: Option<Bytes32>,
    ) -> Self {
        Self {
            provider_inner_puzzle_hash,
            my_coin_id,
            new_metadata,
            new_transfer_program_hash,
        }
    }
}

/// The p2 announced delegated puzzle, which has no curried arguments.
///
/// It runs the delegated puzzle with the delegated solution, and creates a coin announcement of
/// the delegated puzzle's tree hash. It's the inner puzzle of an eve VC, so the coin that funds the
/// launch can assert the conditions that the eve VC outputs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct P2AnnouncedDelegatedPuzzle;

impl Mod for P2AnnouncedDelegatedPuzzle {
    fn mod_reveal() -> Cow<'static, [u8]> {
        Cow::Borrowed(&P2_ANNOUNCED_DELEGATED_PUZZLE)
    }

    fn mod_hash() -> TreeHash {
        TreeHash::new(P2_ANNOUNCED_DELEGATED_PUZZLE_HASH)
    }
}

/// The solution for the [`P2AnnouncedDelegatedPuzzle`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, ToClvm, FromClvm)]
#[clvm(list)]
pub struct P2AnnouncedDelegatedPuzzleSolution<P, S> {
    /// The delegated puzzle to run.
    pub delegated_puzzle: P,
    /// The solution to the delegated puzzle.
    pub delegated_solution: S,
}

impl<P, S> P2AnnouncedDelegatedPuzzleSolution<P, S> {
    /// Creates a new [`P2AnnouncedDelegatedPuzzleSolution`].
    pub fn new(delegated_puzzle: P, delegated_solution: S) -> Self {
        Self {
            delegated_puzzle,
            delegated_solution,
        }
    }
}

/// The "any can spend" transfer program, which has no curried arguments.
///
/// Its source is `(mod (METADATA conditions . solution) (if solution solution (list METADATA ()
/// ())))`. A revoked VC has this transfer program and nil metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AcsTransferProgram;

impl Mod for AcsTransferProgram {
    fn mod_reveal() -> Cow<'static, [u8]> {
        Cow::Borrowed(&ACS_TRANSFER_PROGRAM)
    }

    fn mod_hash() -> TreeHash {
        TreeHash::new(ACS_TRANSFER_PROGRAM_HASH)
    }
}

/// The transfer program used while a VC is being launched, which has no curried arguments. See
/// [`GUARANTEED_NIL_TRANSFER_PROGRAM`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GuaranteedNilTransferProgram;

impl Mod for GuaranteedNilTransferProgram {
    fn mod_reveal() -> Cow<'static, [u8]> {
        Cow::Borrowed(&GUARANTEED_NIL_TRANSFER_PROGRAM)
    }

    fn mod_hash() -> TreeHash {
        GUARANTEED_NIL_TRANSFER_PROGRAM_HASH
    }
}

/// Curried arguments for the standard VC revocation puzzle, also known as the standard brick
/// puzzle. It's the hidden puzzle of a VC's revocation layer.
///
/// When spent, it recreates the VC with nil metadata and the [`AcsTransferProgram`], and with the
/// revocation layer removed, which revokes the credential. It needs the provider DID to approve
/// this with a puzzle announcement of `sha256(my_coin_id + sha256tree(()) +
/// ACS_TRANSFER_PROGRAM_HASH)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ToClvm, FromClvm)]
#[clvm(curry)]
pub struct StandardVcRevocationPuzzleArgs {
    /// The mod hash of the singleton top layer.
    pub singleton_mod_hash: Bytes32,
    /// The tree hash of the singleton launcher's puzzle hash (as an atom).
    pub singleton_launcher_hash_hash: Bytes32,
    /// The mod hash of the exigent metadata layer.
    pub ownership_layer_mod_hash: Bytes32,
    /// The mod hash of the revocation layer.
    pub revocation_layer_mod_hash: Bytes32,
    /// The transfer program hash that the revoked VC will have.
    pub default_transfer_program_hash: Bytes32,
}

impl StandardVcRevocationPuzzleArgs {
    /// Creates new [`StandardVcRevocationPuzzleArgs`] with the standard curried arguments.
    pub fn new() -> Self {
        Self {
            singleton_mod_hash: SINGLETON_TOP_LAYER_V1_1_HASH.into(),
            singleton_launcher_hash_hash: tree_hash_atom(&SINGLETON_LAUNCHER_HASH).into(),
            ownership_layer_mod_hash: EXIGENT_METADATA_LAYER_HASH.into(),
            revocation_layer_mod_hash: REVOCATION_LAYER_HASH.into(),
            default_transfer_program_hash: ACS_TRANSFER_PROGRAM_HASH.into(),
        }
    }
}

impl Default for StandardVcRevocationPuzzleArgs {
    fn default() -> Self {
        Self::new()
    }
}

impl Mod for StandardVcRevocationPuzzleArgs {
    fn mod_reveal() -> Cow<'static, [u8]> {
        Cow::Borrowed(&STANDARD_VC_REVOCATION_PUZZLE)
    }

    fn mod_hash() -> TreeHash {
        TreeHash::new(STANDARD_VC_REVOCATION_PUZZLE_HASH)
    }
}

/// The solution for the standard VC revocation puzzle. See [`StandardVcRevocationPuzzleArgs`].
///
/// It needs to know about the whole puzzle stack of the VC, so that it can assert its own puzzle
/// hash and solve the covenant layer of the transfer program.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ToClvm, FromClvm)]
#[clvm(list)]
pub struct StandardVcRevocationPuzzleSolution {
    /// The launcher id of the VC.
    pub launcher_id: Bytes32,
    /// The tree hash of the VC's current metadata.
    pub metadata_hash: Bytes32,
    /// The tree hash of the VC's current transfer program.
    pub transfer_program_hash: Bytes32,
    /// The tree hash of the atom [`STANDARD_BRICK_PUZZLE_HASH`].
    pub this_hash_hash: Bytes32,
    /// The p2 puzzle hash of the VC, which the revoked VC is sent to.
    pub inner_puzzle_hash: Bytes32,
    /// The amount of the VC.
    pub my_amount: u64,
    /// The covenant layer's lineage proof for this VC.
    pub lineage_proof: Proof,
    /// The tree hash of the parent VC's metadata.
    pub parent_metadata_hash: Option<Bytes32>,
    /// A value to create a coin announcement of, for fees or the DID to assert. Use [`None`] for
    /// an announcement of nil.
    pub announcement_nonce: Option<Bytes32>,
    /// The inner puzzle hash of the provider DID, and this coin's id.
    pub provider: StandardVcRevocationProvider,
}

/// The provider information in a [`StandardVcRevocationPuzzleSolution`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, ToClvm, FromClvm)]
#[clvm(list)]
pub struct StandardVcRevocationProvider {
    /// The inner puzzle hash of the provider DID, which must create the puzzle announcement.
    pub provider_inner_puzzle_hash: Bytes32,
    /// The coin id of the VC being revoked.
    pub my_coin_id: Bytes32,
}

/// The "magic" condition that a VC's inner puzzle outputs to run the transfer program of the
/// exigent metadata layer.
///
/// It's `(-10 lineage_proof (parent_metadata_hash launcher_id) transfer_program_solution)`. The
/// exigent metadata layer removes it and runs the transfer program (through the covenant adapter
/// and covenant layer) with the rest of the condition. A VC must output exactly one per spend.
///
/// The transfer program solution decides what happens (see [`EmlUpdateMetadataWithDidArgs`]):
/// [`None`] keeps the metadata, an [`EmlUpdateMetadataWithDidSolution`] lets the provider DID
/// update the proofs, and a transfer program hash atom revokes the VC.
#[derive(ToClvm, FromClvm)]
#[apply_constants]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[clvm(list)]
pub struct VcMagicCondition<S> {
    /// The opcode, which is always `-10`.
    #[clvm(constant = -10)]
    pub opcode: i8,
    /// The covenant layer's lineage proof.
    pub lineage_proof: Proof,
    /// The solution to the EML covenant morpher.
    pub morpher_solution: EmlCovenantMorpherSolution,
    /// The solution to the DID transfer program.
    pub transfer_program_solution: S,
}

impl<S> VcMagicCondition<S> {
    /// Creates a new [`VcMagicCondition`].
    pub fn new(
        lineage_proof: Proof,
        morpher_solution: EmlCovenantMorpherSolution,
        transfer_program_solution: S,
    ) -> Self {
        Self {
            lineage_proof,
            morpher_solution,
            transfer_program_solution,
        }
    }
}

/// The magic condition that the eve VC outputs to set the provider id and transfer program. See
/// [`GUARANTEED_NIL_TRANSFER_PROGRAM`].
#[derive(ToClvm, FromClvm)]
#[apply_constants]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[clvm(list)]
pub struct VcLaunchMagicCondition {
    /// The opcode, which is always `-10`.
    #[clvm(constant = -10)]
    pub opcode: i8,
    /// The launcher id of the provider DID.
    pub proof_provider: Bytes32,
    /// The transfer program hash of the VC.
    pub transfer_program_hash: Bytes32,
}

impl VcLaunchMagicCondition {
    /// Creates a new [`VcLaunchMagicCondition`].
    pub fn new(proof_provider: Bytes32, transfer_program_hash: Bytes32) -> Self {
        Self {
            proof_provider,
            transfer_program_hash,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::assert_puzzle_hash;

    #[test]
    fn test_puzzle_hashes() -> anyhow::Result<()> {
        assert_puzzle_hash!(GUARANTEED_NIL_TRANSFER_PROGRAM => GUARANTEED_NIL_TRANSFER_PROGRAM_HASH);
        assert_eq!(
            StandardVcRevocationPuzzleArgs::new().curry_tree_hash(),
            STANDARD_BRICK_PUZZLE_HASH
        );
        assert_eq!(
            EmlUpdateMetadataWithDidArgs::new().curry_tree_hash(),
            EML_DID_TRANSFER_PROGRAM_HASH
        );
        Ok(())
    }
}
