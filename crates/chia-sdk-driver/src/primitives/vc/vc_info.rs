use chia_protocol::Bytes32;
use chia_puzzle_types::singleton::SingletonArgs;
use chia_sdk_types::{
    Mod,
    puzzles::{
        CovenantLayerArgs, EML_DID_TRANSFER_PROGRAM_HASH, EmlCovenantMorpherArgs,
        EmlTransferProgramCovenantAdapterArgs, ExigentMetadataLayerArgs,
        GUARANTEED_NIL_TRANSFER_PROGRAM_HASH, P2AnnouncedDelegatedPuzzle, RevocationArgs,
        STANDARD_BRICK_PUZZLE_HASH,
    },
};
use clvm_traits::FromClvm;
use clvm_utils::{ToTreeHash, TreeHash};
use clvmr::{Allocator, NodePtr};

use crate::{
    CovenantLayer, DidTransferProgram, DriverError, EmlCovenantMorpher, ExigentMetadataLayer,
    Layer, Puzzle, RevocationLayer, SingletonInfo, SingletonLayer, TransferProgramCovenantAdapter,
};

/// The metadata of a VC's [`ExigentMetadataLayer`], which is `(proof_provider . proof_hash)`.
pub type VcMetadata = (Bytes32, Option<Bytes32>);

/// The transfer program of a VC: the [`DidTransferProgram`] in a [`CovenantLayer`] with an
/// [`EmlCovenantMorpher`], adapted with a [`TransferProgramCovenantAdapter`].
pub type VcTransferProgram =
    TransferProgramCovenantAdapter<CovenantLayer<EmlCovenantMorpher, DidTransferProgram>>;

/// The layers of a VC's inner puzzle: an [`ExigentMetadataLayer`] around a [`RevocationLayer`]
/// whose hidden puzzle is the [`StandardBrickPuzzle`](crate::StandardBrickPuzzle).
pub type VcInnerLayers = ExigentMetadataLayer<VcMetadata, VcTransferProgram, RevocationLayer>;

/// The full layers of a VC puzzle. See [`VcInnerLayers`].
pub type VcLayers = SingletonLayer<VcInnerLayers>;

/// Information needed to construct the outer puzzle of a [`Vc`](crate::Vc).
/// It does not include the p2 puzzle, which must be stored separately.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VcInfo {
    /// The coin id of the launcher coin that created this VC's singleton.
    pub launcher_id: Bytes32,
    /// The launcher id of the DID that can update the proofs and revoke the VC.
    pub proof_provider: Bytes32,
    /// The tree hash of the proofs that the provider attests to, or [`None`] if it hasn't set any
    /// yet (such as when the VC was just launched).
    pub proof_hash: Option<Bytes32>,
    /// The hash of the p2 puzzle, which owns the VC.
    pub p2_puzzle_hash: Bytes32,
}

impl VcInfo {
    /// Creates a new [`VcInfo`] from its fields.
    pub fn new(
        launcher_id: Bytes32,
        proof_provider: Bytes32,
        proof_hash: Option<Bytes32>,
        p2_puzzle_hash: Bytes32,
    ) -> Self {
        Self {
            launcher_id,
            proof_provider,
            proof_hash,
            p2_puzzle_hash,
        }
    }

    /// The hash of the inner puzzle of the eve VC, which is the same for every VC. It's an
    /// [`ExigentMetadataLayer`] with nil metadata, the
    /// [`GuaranteedNilTransferProgram`](chia_sdk_types::puzzles::GuaranteedNilTransferProgram),
    /// and the [`P2AnnouncedDelegatedPuzzle`].
    pub fn eve_inner_puzzle_hash() -> TreeHash {
        ExigentMetadataLayerArgs::curry_tree_hash_from(
            ().tree_hash(),
            GUARANTEED_NIL_TRANSFER_PROGRAM_HASH,
            P2AnnouncedDelegatedPuzzle::mod_hash(),
        )
    }

    /// The full puzzle hash of the eve VC for a launcher id. This is the initial puzzle hash of the
    /// covenant layer in the VC's transfer program.
    pub fn eve_puzzle_hash(launcher_id: Bytes32) -> TreeHash {
        SingletonArgs::curry_tree_hash(launcher_id, Self::eve_inner_puzzle_hash())
    }

    /// The tree hash of the VC's metadata, `(proof_provider . proof_hash)`.
    pub fn metadata_hash(&self) -> TreeHash {
        (self.proof_provider, self.proof_hash).tree_hash()
    }

    /// The hash of the VC's transfer program, which only depends on the launcher id.
    pub fn transfer_program_hash(&self) -> TreeHash {
        VcInnerInfo::transfer_program_hash_for(Self::eve_puzzle_hash(self.launcher_id).into())
    }

    /// The hash of the [`RevocationLayer`] around the VC's p2 puzzle, with the standard brick
    /// puzzle as its hidden puzzle.
    ///
    /// This is the inner puzzle of the VC's exigent metadata layer, and the "credential inner
    /// puzzle hash" that the credential restriction layer of a CR-CAT is solved with.
    pub fn revocation_layer_hash(&self) -> TreeHash {
        RevocationArgs::new(STANDARD_BRICK_PUZZLE_HASH.into(), self.p2_puzzle_hash)
            .curry_tree_hash()
    }

    /// The information about the VC's inner puzzle (its exigent metadata layer).
    pub fn inner_info(&self) -> VcInnerInfo {
        VcInnerInfo {
            covenant_initial_puzzle_hash: Self::eve_puzzle_hash(self.launcher_id).into(),
            proof_provider: self.proof_provider,
            proof_hash: self.proof_hash,
            p2_puzzle_hash: self.p2_puzzle_hash,
        }
    }

    /// Calculates the full puzzle hash of a VC from the parts that a credential restriction layer
    /// knows about: the launcher id, the proof provider, the proof hash, and the credential inner
    /// puzzle hash (see [`VcInfo::revocation_layer_hash`]).
    ///
    /// This matches `create_vc_puzhash` in `credential_restriction.clsp`, so it's the puzzle hash
    /// whose announcements a CR-CAT asserts.
    pub fn puzzle_hash_from_parts(
        launcher_id: Bytes32,
        proof_provider: Bytes32,
        proof_hash: Option<Bytes32>,
        credential_inner_puzzle_hash: TreeHash,
    ) -> TreeHash {
        let initial_puzzle_hash = Self::eve_puzzle_hash(launcher_id);
        let inner_puzzle_hash = ExigentMetadataLayerArgs::curry_tree_hash_from(
            (proof_provider, proof_hash).tree_hash(),
            VcInnerInfo::transfer_program_hash_for(initial_puzzle_hash.into()),
            credential_inner_puzzle_hash,
        );
        SingletonArgs::curry_tree_hash(launcher_id, inner_puzzle_hash)
    }

    /// Constructs the [`VcLayers`] for this VC.
    pub fn into_layers(self) -> VcLayers {
        SingletonLayer::new(self.launcher_id, self.inner_info().into_layers())
    }

    /// Parses a [`VcInfo`] from the full puzzle of a VC.
    ///
    /// Returns [`None`] if the puzzle isn't a VC, including when it's an eve VC that's being
    /// launched (see [`Vc::is_vc_puzzle`](crate::Vc::is_vc_puzzle)) or a revoked VC.
    pub fn parse(allocator: &Allocator, puzzle: Puzzle) -> Result<Option<Self>, DriverError> {
        let Some(singleton) = SingletonLayer::<Puzzle>::parse_puzzle(allocator, puzzle)? else {
            return Ok(None);
        };

        let Some(inner) = VcInnerInfo::parse(allocator, singleton.inner_puzzle)? else {
            return Ok(None);
        };

        if !inner.has_launcher_id(singleton.launcher_id) {
            return Ok(None);
        }

        Ok(Some(Self {
            launcher_id: singleton.launcher_id,
            proof_provider: inner.proof_provider,
            proof_hash: inner.proof_hash,
            p2_puzzle_hash: inner.p2_puzzle_hash,
        }))
    }
}

impl SingletonInfo for VcInfo {
    fn launcher_id(&self) -> Bytes32 {
        self.launcher_id
    }

    fn inner_puzzle_hash(&self) -> TreeHash {
        self.inner_info().tree_hash()
    }
}

/// The information in a VC's inner puzzle (the [`VcInnerLayers`]), which is everything inside the
/// singleton layer.
///
/// The launcher id isn't part of the inner puzzle directly, but the covenant layer commits to the
/// eve VC's puzzle hash, which depends on it. Use [`VcInnerInfo::has_launcher_id`] to check it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VcInnerInfo {
    /// The initial puzzle hash of the covenant layer, which is the puzzle hash of the eve VC.
    pub covenant_initial_puzzle_hash: Bytes32,
    /// The launcher id of the DID that can update the proofs and revoke the VC.
    pub proof_provider: Bytes32,
    /// The tree hash of the proofs, or [`None`] if there aren't any.
    pub proof_hash: Option<Bytes32>,
    /// The hash of the p2 puzzle, which owns the VC.
    pub p2_puzzle_hash: Bytes32,
}

impl VcInnerInfo {
    /// Calculates the hash of a VC's transfer program from the initial puzzle hash of its covenant.
    pub fn transfer_program_hash_for(covenant_initial_puzzle_hash: Bytes32) -> TreeHash {
        let covenant_hash = CovenantLayerArgs::new(
            covenant_initial_puzzle_hash,
            EmlCovenantMorpherArgs::new(EML_DID_TRANSFER_PROGRAM_HASH.into()).morpher_hash(),
            EML_DID_TRANSFER_PROGRAM_HASH,
        )
        .curry_tree_hash();
        EmlTransferProgramCovenantAdapterArgs::new(covenant_hash).curry_tree_hash()
    }

    /// Returns `true` if the covenant layer commits to the eve VC of the launcher id.
    pub fn has_launcher_id(&self, launcher_id: Bytes32) -> bool {
        self.covenant_initial_puzzle_hash == VcInfo::eve_puzzle_hash(launcher_id).into()
    }

    /// Constructs the [`VcInnerLayers`].
    pub fn into_layers(self) -> VcInnerLayers {
        let did_transfer_program = DidTransferProgram::new();
        ExigentMetadataLayer::new(
            (self.proof_provider, self.proof_hash),
            TransferProgramCovenantAdapter::new(CovenantLayer::new(
                self.covenant_initial_puzzle_hash,
                EmlCovenantMorpher::new(did_transfer_program.tree_hash().into()),
                did_transfer_program,
            )),
            RevocationLayer::new(STANDARD_BRICK_PUZZLE_HASH.into(), self.p2_puzzle_hash),
        )
    }

    /// Parses the [`VcInnerInfo`] from a VC's inner puzzle (its exigent metadata layer).
    ///
    /// Returns [`None`] if the puzzle isn't the inner puzzle of a VC. Every part of the puzzle
    /// other than the metadata, covenant initial puzzle hash, and p2 puzzle hash must be standard.
    pub fn parse(allocator: &Allocator, puzzle: Puzzle) -> Result<Option<Self>, DriverError> {
        let Some(layers) =
            ExigentMetadataLayer::<NodePtr, VcTransferProgram, RevocationLayer>::parse_puzzle(
                allocator, puzzle,
            )?
        else {
            return Ok(None);
        };

        let Ok((proof_provider, proof_hash)) = VcMetadata::from_clvm(allocator, layers.metadata)
        else {
            return Ok(None);
        };

        let covenant = layers.transfer_program.covenant_layer;

        if !covenant.inner_puzzle.is_standard()
            || covenant.parent_morpher.transfer_program_hash
                != covenant.inner_puzzle.tree_hash().into()
            || layers.inner_puzzle.hidden_puzzle_hash != STANDARD_BRICK_PUZZLE_HASH.into()
        {
            return Ok(None);
        }

        let info = Self {
            covenant_initial_puzzle_hash: covenant.initial_puzzle_hash,
            proof_provider,
            proof_hash,
            p2_puzzle_hash: layers.inner_puzzle.inner_puzzle_hash,
        };

        // Every fixed argument has been checked, but this makes sure that the puzzle is exactly
        // what would be reconstructed from the parsed info.
        if info.tree_hash() != puzzle.curried_puzzle_hash() {
            return Ok(None);
        }

        Ok(Some(info))
    }
}

impl ToTreeHash for VcInnerInfo {
    fn tree_hash(&self) -> TreeHash {
        ExigentMetadataLayerArgs::curry_tree_hash_from(
            (self.proof_provider, self.proof_hash).tree_hash(),
            Self::transfer_program_hash_for(self.covenant_initial_puzzle_hash),
            RevocationArgs::new(STANDARD_BRICK_PUZZLE_HASH.into(), self.p2_puzzle_hash)
                .curry_tree_hash(),
        )
    }
}
