use chia_protocol::Bytes32;
use chia_puzzle_types::{
    EveProof, LineageProof, Memos, Proof,
    singleton::{SingletonArgs, SingletonSolution},
};
use chia_sdk_types::{
    Condition, Conditions, announcement_id,
    puzzles::{
        ExigentMetadataLayerArgs, ExigentMetadataLayerSolution,
        GUARANTEED_NIL_TRANSFER_PROGRAM_HASH, GuaranteedNilTransferProgram,
        P2AnnouncedDelegatedPuzzle, P2AnnouncedDelegatedPuzzleSolution, VcLaunchMagicCondition,
    },
};
use clvmr::NodePtr;

use crate::{DriverError, Launcher, SingletonInfo, Spend, SpendContext};

use super::{Vc, VcCovenantProof, VcInfo};

impl Launcher {
    /// Launches a [`Vc`] owned by the given p2 puzzle hash, whose proofs are provided by the DID
    /// with the launcher id `proof_provider`. The VC starts without any proofs.
    ///
    /// This spends the launcher, and then the eve VC, which sets the provider and transfer program
    /// and creates the real VC with the memos. Both spends are added to the [`SpendContext`].
    ///
    /// Returns the conditions that the launcher's parent must output: the conditions this
    /// [`Launcher`] was constructed with, an assertion of the launcher's announcement, and an
    /// assertion of the eve VC's announcement (which commits to the VC that will be created).
    /// Also returns the launched [`Vc`].
    pub fn mint_vc(
        self,
        ctx: &mut SpendContext,
        proof_provider: Bytes32,
        p2_puzzle_hash: Bytes32,
        memos: Memos<NodePtr>,
    ) -> Result<(Conditions, Vc), DriverError> {
        let launcher_coin = self.coin();
        let launcher_id = launcher_coin.coin_id();
        let amount = self.singleton_amount();

        let eve_inner_puzzle_hash = VcInfo::eve_inner_puzzle_hash();
        let (conditions, eve_coin) = self.spend(ctx, eve_inner_puzzle_hash.into(), ())?;

        let info = VcInfo::new(launcher_id, proof_provider, None, p2_puzzle_hash);

        // The eve VC creates the real VC, wrapped in the revocation layer. The exigent metadata
        // layer runs the transfer program with the magic condition, which sets the provider and
        // the real transfer program. The remark is used to find the p2 puzzle hash when syncing.
        let remark = ctx.alloc(&[p2_puzzle_hash])?;
        let magic = ctx.alloc(&VcLaunchMagicCondition::new(
            proof_provider,
            info.transfer_program_hash().into(),
        ))?;
        let delegated_spend = ctx.delegated_spend(
            Conditions::new()
                .create_coin(info.revocation_layer_hash().into(), amount, memos)
                .remark(remark)
                .with(Condition::Other(magic)),
        )?;

        let transfer_program = ctx.alloc_mod::<GuaranteedNilTransferProgram>()?;
        let p2_announced_delegated_puzzle = ctx.alloc_mod::<P2AnnouncedDelegatedPuzzle>()?;
        let eml = ctx.curry(ExigentMetadataLayerArgs::new(
            (),
            transfer_program,
            GUARANTEED_NIL_TRANSFER_PROGRAM_HASH.into(),
            p2_announced_delegated_puzzle,
        ))?;
        let eve_puzzle = ctx.curry(SingletonArgs::new(launcher_id, eml))?;
        let eve_solution = ctx.alloc(&SingletonSolution {
            lineage_proof: Proof::Eve(EveProof {
                parent_parent_coin_info: launcher_coin.parent_coin_info,
                parent_amount: launcher_coin.amount,
            }),
            amount,
            inner_solution: ExigentMetadataLayerSolution::new(
                P2AnnouncedDelegatedPuzzleSolution::new(
                    delegated_spend.puzzle,
                    delegated_spend.solution,
                ),
            ),
        })?;

        debug_assert_eq!(ctx.tree_hash(eml), eve_inner_puzzle_hash);

        ctx.spend(eve_coin, Spend::new(eve_puzzle, eve_solution))?;

        let vc = Vc::new(
            chia_protocol::Coin::new(eve_coin.coin_id(), info.puzzle_hash().into(), amount),
            Proof::Lineage(LineageProof {
                parent_parent_coin_info: launcher_id,
                parent_inner_puzzle_hash: eve_inner_puzzle_hash.into(),
                parent_amount: eve_coin.amount,
            }),
            VcCovenantProof::new(
                Proof::Eve(EveProof {
                    parent_parent_coin_info: launcher_id,
                    parent_amount: eve_coin.amount,
                }),
                None,
            ),
            info,
        );

        let delegated_puzzle_hash = ctx.tree_hash(delegated_spend.puzzle);

        Ok((
            conditions.assert_coin_announcement(announcement_id(
                eve_coin.coin_id(),
                delegated_puzzle_hash,
            )),
            vc,
        ))
    }
}
