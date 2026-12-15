use chia_protocol::{Bytes32, Coin};
use chia_puzzle_types::{
    LineageProof, Proof,
    singleton::{SingletonArgs, SingletonSolution},
};
use chia_puzzles::ACS_TRANSFER_PROGRAM_HASH;
use chia_sdk_types::{
    Condition, Conditions, Mod,
    puzzles::{
        AcsTransferProgram, EmlCovenantMorpherSolution, EmlUpdateMetadataWithDidSolution,
        ExigentMetadataLayerSolution, P2AnnouncedDelegatedPuzzleSolution, RevocationSolution,
        STANDARD_BRICK_PUZZLE_HASH, StandardVcRevocationProvider,
        StandardVcRevocationPuzzleSolution, VcLaunchMagicCondition, VcMagicCondition,
    },
    run_puzzle,
};
use chia_sha2::Sha256;
use clvm_traits::FromClvm;
use clvm_utils::{ToTreeHash, tree_hash_atom};
use clvmr::{Allocator, NodePtr, SExp};

use crate::{
    DriverError, ExigentMetadataLayer, Layer, Puzzle, SingletonInfo, SingletonLayer, Spend,
    SpendContext, SpendWithConditions, StandardBrickPuzzle,
};

mod vc_info;
mod vc_launcher;

pub use vc_info::*;

#[cfg(test)]
mod tests;

/// VC test helpers shared with other tests, such as the CR-CAT tests.
#[cfg(test)]
pub(crate) mod vc_test_support {
    pub(crate) use super::tests::{
        LaunchedVc, launch_vc_with_proofs, submit_unsigned, validation_error,
    };
}

/// The lineage proof that the covenant layer in a VC's transfer program needs.
///
/// It's similar to the singleton's lineage proof, but the parent's inner puzzle hash is the hash
/// of its [`RevocationLayer`](crate::RevocationLayer) rather than its exigent metadata layer, and it
/// also includes the tree hash of the parent's metadata. For the first VC after the eve VC, the
/// proof is an [`EveProof`](chia_puzzle_types::EveProof) and there's no parent metadata hash.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VcCovenantProof {
    /// The lineage proof of the parent coin, as the covenant layer expects it.
    pub proof: Proof,
    /// The tree hash of the parent VC's metadata, which is [`None`] if the parent was the eve VC.
    pub parent_metadata_hash: Option<Bytes32>,
}

impl VcCovenantProof {
    /// Creates a new [`VcCovenantProof`].
    pub fn new(proof: Proof, parent_metadata_hash: Option<Bytes32>) -> Self {
        Self {
            proof,
            parent_metadata_hash,
        }
    }
}

/// A verifiable credential (VC), which is a singleton that holds a proof hash attested to by a
/// proof provider DID.
///
/// The VC's p2 puzzle owns it and can spend it freely, but it can only change the proofs with an
/// announcement from the provider DID. The provider DID can also revoke the VC at any time (see
/// [`Vc::activate_backdoor`]), and the owner can revoke it themselves (see [`Vc::revoke`]).
///
/// The p2 puzzle can output arbitrary conditions, such as the puzzle announcements that CR-CATs
/// (credential restricted CATs) assert. However, it must always create the odd-amount child of the
/// singleton and output exactly one magic condition, such as [`Vc::standard_magic_condition`].
/// The high level spend methods handle this for you.
///
/// See [`VcInfo`] for the information needed to construct the puzzle, and
/// [`chia_sdk_types::puzzles`] (the `vc` puzzles, such as
/// [`ExigentMetadataLayerArgs`](chia_sdk_types::puzzles::ExigentMetadataLayerArgs)) for the
/// structure of the puzzle.
///
/// # Example
///
/// Launch a VC, and have its provider DID set the proofs:
///
/// ```
/// use chia_protocol::Bytes32;
/// use chia_sdk_driver::{Launcher, SingletonInfo, SpendContext, StandardLayer};
/// use chia_sdk_test::Simulator;
/// use chia_sdk_types::Conditions;
///
/// let mut sim = Simulator::new();
/// let ctx = &mut SpendContext::new();
///
/// // Create the DID that will provide the proofs.
/// let provider = sim.bls(1);
/// let provider_p2 = StandardLayer::new(provider.pk);
/// let (create_did, did) =
///     Launcher::new(provider.coin.coin_id(), 1).create_simple_did(ctx, &provider_p2)?;
/// provider_p2.spend(ctx, provider.coin, create_did)?;
///
/// // Launch the VC, which is owned by Alice.
/// let alice = sim.bls(1);
/// let alice_p2 = StandardLayer::new(alice.pk);
/// let memos = ctx.hint(alice.puzzle_hash)?;
/// let (mint_vc, vc) = Launcher::new(alice.coin.coin_id(), 1).mint_vc(
///     ctx,
///     did.info.launcher_id,
///     alice.puzzle_hash,
///     memos,
/// )?;
/// alice_p2.spend(ctx, alice.coin, mint_vc)?;
/// sim.spend_coins(ctx.take(), &[provider.sk.clone(), alice.sk.clone()])?;
///
/// // The provider DID approves new proofs with a puzzle announcement.
/// let proof_hash = Bytes32::new([42; 32]);
/// let (announcement, vc) = vc.update_proofs(
///     ctx,
///     &alice_p2,
///     proof_hash,
///     did.info.inner_puzzle_hash().into(),
///     Conditions::new(),
/// )?;
/// let _did = did.update(
///     ctx,
///     &provider_p2,
///     Conditions::new().create_puzzle_announcement(announcement.into()),
/// )?;
/// sim.spend_coins(ctx.take(), &[provider.sk, alice.sk])?;
///
/// assert_eq!(vc.info.proof_hash, Some(proof_hash));
/// assert!(sim.coin_state(vc.coin.coin_id()).is_some());
/// # Ok::<(), anyhow::Error>(())
/// ```
#[must_use]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Vc {
    /// The coin that this [`Vc`] represents.
    pub coin: Coin,
    /// The singleton's lineage proof.
    pub proof: Proof,
    /// The lineage proof for the covenant layer in the transfer program.
    pub covenant_proof: VcCovenantProof,
    /// The information needed to construct the outer puzzle.
    pub info: VcInfo,
}

impl Vc {
    /// Creates a new [`Vc`] from its parts.
    pub fn new(coin: Coin, proof: Proof, covenant_proof: VcCovenantProof, info: VcInfo) -> Self {
        Self {
            coin,
            proof,
            covenant_proof,
            info,
        }
    }

    /// The launcher id of the VC.
    pub fn launcher_id(&self) -> Bytes32 {
        self.info.launcher_id
    }

    /// The launcher id of the DID that provides the proofs.
    pub fn proof_provider(&self) -> Bytes32 {
        self.info.proof_provider
    }

    /// The tree hash of the proofs, or [`None`] if there aren't any.
    pub fn proof_hash(&self) -> Option<Bytes32> {
        self.info.proof_hash
    }

    /// The hash of the VC's revocation layer, which a CR-CAT's credential restriction layer is
    /// solved with. See [`VcInfo::revocation_layer_hash`].
    pub fn credential_inner_puzzle_hash(&self) -> Bytes32 {
        self.info.revocation_layer_hash().into()
    }

    /// The singleton lineage proof that a child of this VC would have.
    pub fn child_lineage_proof(&self) -> LineageProof {
        LineageProof {
            parent_parent_coin_info: self.coin.parent_coin_info,
            parent_inner_puzzle_hash: self.info.inner_puzzle_hash().into(),
            parent_amount: self.coin.amount,
        }
    }

    /// The covenant proof that a child of this VC would have.
    pub fn child_covenant_proof(&self) -> VcCovenantProof {
        VcCovenantProof::new(
            Proof::Lineage(LineageProof {
                parent_parent_coin_info: self.coin.parent_coin_info,
                parent_inner_puzzle_hash: self.info.revocation_layer_hash().into(),
                parent_amount: self.coin.amount,
            }),
            Some(self.info.metadata_hash().into()),
        )
    }

    /// Creates the [`Vc`] that would be the child of this one, with a new p2 puzzle hash, proof
    /// hash, and amount.
    pub fn child(&self, p2_puzzle_hash: Bytes32, proof_hash: Option<Bytes32>, amount: u64) -> Self {
        let info = VcInfo {
            proof_hash,
            p2_puzzle_hash,
            ..self.info
        };

        Self {
            coin: Coin::new(self.coin.coin_id(), info.puzzle_hash().into(), amount),
            proof: Proof::Lineage(self.child_lineage_proof()),
            covenant_proof: self.child_covenant_proof(),
            info,
        }
    }

    /// Creates a magic condition with the given transfer program solution. See
    /// [`VcMagicCondition`].
    pub fn magic_condition<S>(&self, transfer_program_solution: S) -> VcMagicCondition<S> {
        VcMagicCondition::new(
            self.covenant_proof.proof,
            EmlCovenantMorpherSolution::new(
                self.covenant_proof.parent_metadata_hash,
                self.info.launcher_id,
            ),
            transfer_program_solution,
        )
    }

    /// The magic condition that keeps the proofs and transfer program the same. The p2 puzzle
    /// must output it (or another magic condition) on every spend.
    pub fn standard_magic_condition(&self) -> VcMagicCondition<()> {
        self.magic_condition(())
    }

    /// The magic condition that changes the proof hash. The provider DID with the given inner
    /// puzzle hash must create a puzzle announcement of [`Vc::new_proofs_announcement`] in the
    /// same spend bundle.
    pub fn new_proofs_magic_condition(
        &self,
        new_proof_hash: Bytes32,
        provider_inner_puzzle_hash: Bytes32,
    ) -> VcMagicCondition<EmlUpdateMetadataWithDidSolution<Bytes32>> {
        self.magic_condition(EmlUpdateMetadataWithDidSolution::new(
            provider_inner_puzzle_hash,
            self.coin.coin_id(),
            new_proof_hash,
            None,
        ))
    }

    /// The magic condition that revokes the VC, by clearing the metadata and replacing the transfer
    /// program with the [`AcsTransferProgram`](chia_sdk_types::puzzles::AcsTransferProgram).
    pub fn revoke_magic_condition(&self) -> VcMagicCondition<Bytes32> {
        self.magic_condition(ACS_TRANSFER_PROGRAM_HASH.into())
    }

    /// The puzzle announcement message that the provider DID must create to approve a new proof
    /// hash. See [`Vc::new_proofs_magic_condition`].
    pub fn new_proofs_announcement(&self, new_proof_hash: Bytes32) -> Bytes32 {
        let mut hasher = Sha256::new();
        hasher.update(self.coin.coin_id());
        hasher.update(tree_hash_atom(&new_proof_hash));
        Bytes32::new(hasher.finalize())
    }

    /// The puzzle announcement message that the provider DID must create to revoke the VC. See
    /// [`Vc::activate_backdoor`].
    pub fn backdoor_announcement(&self) -> Bytes32 {
        let mut hasher = Sha256::new();
        hasher.update(self.coin.coin_id());
        hasher.update(().tree_hash());
        hasher.update(ACS_TRANSFER_PROGRAM_HASH);
        Bytes32::new(hasher.finalize())
    }

    /// Spends this VC with the provided inner spend of its p2 puzzle.
    /// The spend is added to the [`SpendContext`] for convenience.
    ///
    /// The inner spend must create the odd-amount child and output exactly one magic condition,
    /// such as [`Vc::standard_magic_condition`]. It can output any other conditions, such as
    /// puzzle announcements for CR-CATs.
    ///
    /// Returns the child [`Vc`], or [`None`] if the child isn't a VC (such as when it was
    /// revoked).
    pub fn spend(
        &self,
        ctx: &mut SpendContext,
        inner_spend: Spend,
    ) -> Result<Option<Self>, DriverError> {
        let layers = self.info.into_layers();

        let spend = layers.construct_spend(
            ctx,
            SingletonSolution {
                lineage_proof: self.proof,
                amount: self.coin.amount,
                inner_solution: ExigentMetadataLayerSolution::new(RevocationSolution::new(
                    false,
                    inner_spend.puzzle,
                    inner_spend.solution,
                )),
            },
        )?;

        ctx.spend(self.coin, spend)?;

        let puzzle = Puzzle::parse(ctx, spend.puzzle);
        Self::parse_child(ctx, self.coin, puzzle, spend.solution)
    }

    /// Spends this VC with a p2 puzzle that supports [`SpendWithConditions`]. The conditions must
    /// include the odd-amount child and a magic condition. See [`Vc::spend`].
    pub fn spend_with<I>(
        &self,
        ctx: &mut SpendContext,
        inner: &I,
        conditions: Conditions,
    ) -> Result<Option<Self>, DriverError>
    where
        I: SpendWithConditions,
    {
        let inner_spend = inner.spend_with_conditions(ctx, conditions)?;
        self.spend(ctx, inner_spend)
    }

    /// Transfers this VC to a new p2 puzzle hash without changing its proofs. The child is hinted
    /// with the new p2 puzzle hash.
    ///
    /// The extra conditions are output by the p2 puzzle, so this can also be used to create
    /// puzzle announcements for CR-CATs.
    pub fn transfer<I>(
        self,
        ctx: &mut SpendContext,
        inner: &I,
        p2_puzzle_hash: Bytes32,
        extra_conditions: Conditions,
    ) -> Result<Self, DriverError>
    where
        I: SpendWithConditions,
    {
        let memos = ctx.hint(p2_puzzle_hash)?;
        let magic = ctx.alloc(&self.standard_magic_condition())?;
        let conditions = extra_conditions
            .create_coin(p2_puzzle_hash, self.coin.amount, memos)
            .with(Condition::Other(magic));

        self.spend_with(ctx, inner, conditions)?;

        Ok(self.child(p2_puzzle_hash, self.info.proof_hash, self.coin.amount))
    }

    /// Updates the proof hash of this VC, keeping the same owner.
    ///
    /// The provider DID with the given inner puzzle hash must create a puzzle announcement of the
    /// returned message in the same spend bundle. Returns the message and the child [`Vc`].
    pub fn update_proofs<I>(
        self,
        ctx: &mut SpendContext,
        inner: &I,
        new_proof_hash: Bytes32,
        provider_inner_puzzle_hash: Bytes32,
        extra_conditions: Conditions,
    ) -> Result<(Bytes32, Self), DriverError>
    where
        I: SpendWithConditions,
    {
        let p2_puzzle_hash = self.info.p2_puzzle_hash;
        let memos = ctx.hint(p2_puzzle_hash)?;
        let magic = ctx
            .alloc(&self.new_proofs_magic_condition(new_proof_hash, provider_inner_puzzle_hash))?;
        let conditions = extra_conditions
            .create_coin(p2_puzzle_hash, self.coin.amount, memos)
            .with(Condition::Other(magic));

        self.spend_with(ctx, inner, conditions)?;

        Ok((
            self.new_proofs_announcement(new_proof_hash),
            self.child(p2_puzzle_hash, Some(new_proof_hash), self.coin.amount),
        ))
    }

    /// Revokes this VC as its owner, by clearing the proofs and provider and replacing the transfer
    /// program with the [`AcsTransferProgram`](chia_sdk_types::puzzles::AcsTransferProgram).
    ///
    /// The singleton is kept, but it's no longer a VC. Returns the child coin.
    pub fn revoke<I>(
        self,
        ctx: &mut SpendContext,
        inner: &I,
        extra_conditions: Conditions,
    ) -> Result<Coin, DriverError>
    where
        I: SpendWithConditions,
    {
        let p2_puzzle_hash = self.info.p2_puzzle_hash;
        let memos = ctx.hint(p2_puzzle_hash)?;
        let magic = ctx.alloc(&self.revoke_magic_condition())?;
        let conditions = extra_conditions
            .create_coin(p2_puzzle_hash, self.coin.amount, memos)
            .with(Condition::Other(magic));

        self.spend_with(ctx, inner, conditions)?;

        let inner_puzzle_hash = ExigentMetadataLayer::new(
            (),
            AcsTransferProgram::mod_hash(),
            self.info.revocation_layer_hash(),
        )
        .tree_hash();

        Ok(Coin::new(
            self.coin.coin_id(),
            SingletonArgs::curry_tree_hash(self.info.launcher_id, inner_puzzle_hash).into(),
            self.coin.amount,
        ))
    }

    /// Spends the VC with its hidden puzzle (the [`StandardBrickPuzzle`]), which lets the provider
    /// DID revoke it. The spend is added to the [`SpendContext`].
    ///
    /// The provider DID with the given inner puzzle hash must create a puzzle announcement of the
    /// returned message ([`Vc::backdoor_announcement`]) in the same spend bundle. The VC also
    /// creates a coin announcement of the nonce (or nil), which can be used to tie it to a fee.
    ///
    /// The VC is recreated without its revocation layer, with nil metadata and the
    /// [`AcsTransferProgram`](chia_sdk_types::puzzles::AcsTransferProgram), so it's no longer a VC.
    pub fn activate_backdoor(
        &self,
        ctx: &mut SpendContext,
        provider_inner_puzzle_hash: Bytes32,
        announcement_nonce: Option<Bytes32>,
    ) -> Result<Bytes32, DriverError> {
        let brick_puzzle = StandardBrickPuzzle::new().construct_puzzle(ctx)?;
        let brick_solution = ctx.alloc(&StandardVcRevocationPuzzleSolution {
            launcher_id: self.info.launcher_id,
            metadata_hash: self.info.metadata_hash().into(),
            transfer_program_hash: self.info.transfer_program_hash().into(),
            this_hash_hash: tree_hash_atom(&STANDARD_BRICK_PUZZLE_HASH.to_bytes()).into(),
            inner_puzzle_hash: self.info.p2_puzzle_hash,
            my_amount: self.coin.amount,
            lineage_proof: self.covenant_proof.proof,
            parent_metadata_hash: self.covenant_proof.parent_metadata_hash,
            announcement_nonce,
            provider: StandardVcRevocationProvider {
                provider_inner_puzzle_hash,
                my_coin_id: self.coin.coin_id(),
            },
        })?;

        let layers = self.info.into_layers();

        let spend = layers.construct_spend(
            ctx,
            SingletonSolution {
                lineage_proof: self.proof,
                amount: self.coin.amount,
                inner_solution: ExigentMetadataLayerSolution::new(RevocationSolution::new(
                    true,
                    brick_puzzle,
                    brick_solution,
                )),
            },
        )?;

        ctx.spend(self.coin, spend)?;

        Ok(self.backdoor_announcement())
    }

    /// Returns `true` if the puzzle is a VC, or an eve VC that's in the process of being launched.
    pub fn is_vc_puzzle(allocator: &Allocator, puzzle: Puzzle) -> Result<bool, DriverError> {
        let Some(singleton) = SingletonLayer::<Puzzle>::parse_puzzle(allocator, puzzle)? else {
            return Ok(false);
        };

        if singleton.inner_puzzle.curried_puzzle_hash() == VcInfo::eve_inner_puzzle_hash() {
            return Ok(true);
        }

        Ok(VcInfo::parse(allocator, puzzle)?.is_some())
    }

    /// Parses the child of a VC (or eve VC) from the parent coin spend.
    ///
    /// Returns [`None`] if the parent isn't a VC, or if the child isn't a VC because it was revoked
    /// (by the owner or with the provider's backdoor) or its transfer program was replaced.
    ///
    /// Unlike some other primitives, the child is fully determined by the parent spend, so its
    /// puzzle hash is checked against the coin that was actually created.
    pub fn parse_child(
        allocator: &mut Allocator,
        parent_coin: Coin,
        parent_puzzle: Puzzle,
        parent_solution: NodePtr,
    ) -> Result<Option<Self>, DriverError> {
        let Some(singleton) = SingletonLayer::<Puzzle>::parse_puzzle(allocator, parent_puzzle)?
        else {
            return Ok(None);
        };

        let launcher_id = singleton.launcher_id;
        let parent_inner_puzzle_hash = singleton.inner_puzzle.curried_puzzle_hash();
        let singleton_solution =
            SingletonSolution::<NodePtr>::from_clvm(allocator, parent_solution)?;
        let eml_solution = ExigentMetadataLayerSolution::<NodePtr>::from_clvm(
            allocator,
            singleton_solution.inner_solution,
        )?;

        let (info, covenant_proof) = if parent_inner_puzzle_hash == VcInfo::eve_inner_puzzle_hash()
        {
            let solution = P2AnnouncedDelegatedPuzzleSolution::<NodePtr, NodePtr>::from_clvm(
                allocator,
                eml_solution.inner_solution,
            )?;
            let output = run_puzzle(
                allocator,
                solution.delegated_puzzle,
                solution.delegated_solution,
            )?;
            let conditions = Vec::<NodePtr>::from_clvm(allocator, output)?;

            let mut p2_puzzle_hash = None;
            let mut proof_provider = None;

            for condition in conditions {
                if p2_puzzle_hash.is_none()
                    && let Ok(Condition::Remark(remark)) =
                        Condition::<NodePtr>::from_clvm(allocator, condition)
                    && let Ok((hash, _)) = <(Bytes32, NodePtr)>::from_clvm(allocator, remark.rest)
                {
                    p2_puzzle_hash = Some(hash);
                } else if proof_provider.is_none()
                    && let Ok(magic) = VcLaunchMagicCondition::from_clvm(allocator, condition)
                {
                    proof_provider = Some(magic.proof_provider);
                }
            }

            let (Some(p2_puzzle_hash), Some(proof_provider)) = (p2_puzzle_hash, proof_provider)
            else {
                return Ok(None);
            };

            (
                VcInfo::new(launcher_id, proof_provider, None, p2_puzzle_hash),
                VcCovenantProof::new(
                    Proof::Eve(chia_puzzle_types::EveProof {
                        parent_parent_coin_info: parent_coin.parent_coin_info,
                        parent_amount: parent_coin.amount,
                    }),
                    None,
                ),
            )
        } else {
            let Some(parent_info) = VcInfo::parse(allocator, parent_puzzle)? else {
                return Ok(None);
            };

            let solution = RevocationSolution::<NodePtr, NodePtr>::from_clvm(
                allocator,
                eml_solution.inner_solution,
            )?;

            // The backdoor removes the revocation layer and the metadata, so the child isn't a VC.
            if solution.hidden {
                return Ok(None);
            }

            let output = run_puzzle(allocator, solution.puzzle, solution.solution)?;
            let conditions = Vec::<NodePtr>::from_clvm(allocator, output)?;

            let mut p2_puzzle_hash = None;
            let mut magic = None;

            for condition in conditions {
                if let Ok(Condition::CreateCoin(create_coin)) =
                    Condition::<NodePtr>::from_clvm(allocator, condition)
                {
                    if p2_puzzle_hash.is_none() && create_coin.amount % 2 == 1 {
                        p2_puzzle_hash = Some(create_coin.puzzle_hash);
                    }
                } else if magic.is_none()
                    && let Ok(condition) =
                        VcMagicCondition::<NodePtr>::from_clvm(allocator, condition)
                {
                    magic = Some(condition);
                }
            }

            let (Some(p2_puzzle_hash), Some(magic)) = (p2_puzzle_hash, magic) else {
                return Ok(None);
            };

            let proof_hash = if is_nil(allocator, magic.transfer_program_solution) {
                parent_info.proof_hash
            } else if let Ok(update) = EmlUpdateMetadataWithDidSolution::<Bytes32>::from_clvm(
                allocator,
                magic.transfer_program_solution,
            ) && update.new_transfer_program_hash.is_none()
            {
                Some(update.new_metadata)
            } else {
                // The VC was revoked, its proofs were cleared, or its transfer program was
                // replaced.
                return Ok(None);
            };

            (
                VcInfo::new(
                    launcher_id,
                    parent_info.proof_provider,
                    proof_hash,
                    p2_puzzle_hash,
                ),
                VcCovenantProof::new(
                    Proof::Lineage(LineageProof {
                        parent_parent_coin_info: parent_coin.parent_coin_info,
                        parent_inner_puzzle_hash: parent_info.revocation_layer_hash().into(),
                        parent_amount: parent_coin.amount,
                    }),
                    Some(parent_info.metadata_hash().into()),
                ),
            )
        };

        // Find the coin that was actually created, to make sure that the child is the VC we expect.
        let output = run_puzzle(allocator, parent_puzzle.ptr(), parent_solution)?;
        let conditions = Vec::<Condition>::from_clvm(allocator, output)?;

        let Some(create_coin) = conditions
            .into_iter()
            .filter_map(Condition::into_create_coin)
            .find(|create_coin| create_coin.amount % 2 == 1)
        else {
            return Ok(None);
        };

        if create_coin.puzzle_hash != info.puzzle_hash().into() {
            return Ok(None);
        }

        Ok(Some(Self {
            coin: Coin::new(
                parent_coin.coin_id(),
                create_coin.puzzle_hash,
                create_coin.amount,
            ),
            proof: Proof::Lineage(LineageProof {
                parent_parent_coin_info: parent_coin.parent_coin_info,
                parent_inner_puzzle_hash: parent_inner_puzzle_hash.into(),
                parent_amount: parent_coin.amount,
            }),
            covenant_proof,
            info,
        }))
    }
}

fn is_nil(allocator: &Allocator, ptr: NodePtr) -> bool {
    matches!(allocator.sexp(ptr), SExp::Atom) && allocator.atom_len(ptr) == 0
}
