use chia_protocol::Bytes32;
use chia_puzzle_types::singleton::SingletonStruct;
use chia_sdk_types::{
    Conditions, Mod, announcement_id,
    puzzles::{
        CatalogOtherPrecommitData, CatalogRefundActionArgs, CatalogRefundActionSolution,
        CatalogSlotValue, DefaultCatMakerArgs, PrecommitSpendMode, PuzzleAndSolution,
        SlotNeigborsInfo,
    },
};
use clvm_traits::ToClvm;
use clvm_utils::{ToTreeHash, TreeHash};
use clvmr::NodePtr;

use crate::{
    CatalogPrecommitValue, CatalogRegistry, CatalogRegistryConstants,
    CatalogRegistryCreatedAnnouncementPrefix, CatalogRegistryState, DriverError, PrecommitCoin,
    PrecommitLayer, SingletonAction, Slot, Spend, SpendContext,
};

use super::{super::checked_add, CatalogRefundActionLog};

/// The `CATalog` action that refunds a [`PrecommitCoin`] that can't be used for a registration.
///
/// The precommit coin is spent in refund mode, which sends it back to its refund puzzle hash.
/// If it paid the current price with the current CAT maker, the action also needs the slot of
/// the precommitted asset id.
///
/// Use [`SingletonAction::from_constants`] to create it from a registry's constants.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CatalogRefundAction {
    /// The launcher id of the `CATalog` registry.
    pub launcher_id: Bytes32,
    /// The relative block height of the registry's precommit coins.
    pub relative_block_height: u32,
    /// The puzzle hash that receives the payments of the registry's precommit coins.
    pub payout_puzzle_hash: Bytes32,
}

impl ToTreeHash for CatalogRefundAction {
    fn tree_hash(&self) -> TreeHash {
        Self::new_args(
            self.launcher_id,
            self.relative_block_height,
            self.payout_puzzle_hash,
        )
        .curry_tree_hash()
    }
}

impl SingletonAction<CatalogRegistry> for CatalogRefundAction {
    fn from_constants(constants: &CatalogRegistryConstants) -> Self {
        Self {
            launcher_id: constants.launcher_id,
            relative_block_height: constants.relative_block_height,
            payout_puzzle_hash: constants.precommit_payout_puzzle_hash,
        }
    }
}

impl CatalogRefundAction {
    /// Creates the curried arguments of the action puzzle.
    pub fn new_args(
        launcher_id: Bytes32,
        relative_block_height: u32,
        payout_puzzle_hash: Bytes32,
    ) -> CatalogRefundActionArgs {
        CatalogRefundActionArgs {
            precommit_1st_curry_hash: PrecommitLayer::<()>::first_curry_hash(
                SingletonStruct::new(launcher_id).tree_hash().into(),
                relative_block_height,
                payout_puzzle_hash,
            )
            .into(),
            slot_1st_curry_hash: Slot::<CatalogSlotValue>::first_curry_hash(launcher_id, 0).into(),
        }
    }

    /// Constructs the action puzzle.
    ///
    /// # Errors
    ///
    /// Returns an error if the puzzle can't be allocated.
    pub fn construct_puzzle(&self, ctx: &mut SpendContext) -> Result<NodePtr, DriverError> {
        ctx.curry(Self::new_args(
            self.launcher_id,
            self.relative_block_height,
            self.payout_puzzle_hash,
        ))
    }

    /// Parses an action solution into a [`CatalogRefundActionLog`].
    ///
    /// `state` is the registry state when the action ran.
    ///
    /// # Errors
    ///
    /// Returns an error if the solution can't be parsed.
    pub fn get_log(
        ctx: &mut SpendContext,
        solution: NodePtr,
        state: CatalogRegistryState,
    ) -> Result<CatalogRefundActionLog, DriverError> {
        let (cat_maker, (other_data, (precommit_amount, (neighbors, slot_counter)))) = ctx
            .extract::<(
                PuzzleAndSolution<NodePtr, NodePtr>,
                ((Bytes32, (NodePtr, NodePtr)), (u64, (NodePtr, NodePtr))),
            )>(solution)?;
        let (tail_hash, (initial_inner_puzzle_hash, _)) = other_data;

        let cat_maker_hash = ctx.tree_hash(cat_maker.puzzle).into();
        let slot_required = state.registration_price == precommit_amount
            && state.cat_maker_puzzle_hash == cat_maker_hash;

        // The puzzle doesn't check the values of the slot if it doesn't spend it
        let spent_slot = if slot_required {
            ctx.extract::<Option<SlotNeigborsInfo>>(neighbors)?
                .map(|neighbors| {
                    Ok::<_, DriverError>(CatalogSlotValue {
                        counter: ctx.extract(slot_counter)?,
                        asset_id: tail_hash,
                        neighbors,
                    })
                })
                .transpose()?
        } else {
            None
        };

        let created_slot = spent_slot
            .map(|mut slot| {
                slot.counter = checked_add(slot.counter, 1)?;
                Ok::<_, DriverError>(slot)
            })
            .transpose()?;

        Ok(CatalogRefundActionLog {
            spent_slot,
            created_slot,
            registered_tail_hash: tail_hash,
            registered_initial_inner_puzzle_hash: ctx.extract(initial_inner_puzzle_hash).ok(),
            precommit_amount,
        })
    }

    /// Refunds `precommit_coin` in the pending spend of `catalog`.
    ///
    /// `tail_hash` is the precommitted asset id. `slot` is its slot, which is required if it's
    /// registered and the precommit coin matches the registry's current CAT maker and price, in which
    /// case the action spends and recreates the slot. Otherwise, the action doesn't use the slot, and
    /// it isn't spent if provided. `neighbors` is only used if there's no slot, since the slot has
    /// its own.
    ///
    /// Returns a condition that asserts the registry's refund announcement. Include it in another
    /// spend in the same bundle so that the refund can't be separated from it.
    ///
    /// # Errors
    ///
    /// Returns an error if any of the spends can't be created.
    pub fn spend(
        self,
        ctx: &mut SpendContext,
        catalog: &mut CatalogRegistry,
        tail_hash: Bytes32,
        neighbors: Option<SlotNeigborsInfo>,
        precommit_coin: &PrecommitCoin<CatalogPrecommitValue>,
        slot: Option<Slot<CatalogSlotValue>>,
    ) -> Result<Conditions, DriverError> {
        // calculate announcement
        let refund_announcement = CatalogRegistryCreatedAnnouncementPrefix::refund(
            tail_hash,
            precommit_coin.value.initial_inner_puzzle_hash,
        );

        let secure_conditions = Conditions::new().assert_puzzle_announcement(announcement_id(
            catalog.coin.puzzle_hash,
            refund_announcement,
        ));

        // spend precommit coin
        let spender_inner_puzzle_hash = catalog.info.inner_puzzle_hash().into();
        let initial_inner_puzzle_hash = precommit_coin.value.initial_inner_puzzle_hash;
        precommit_coin.spend(ctx, PrecommitSpendMode::REFUND, spender_inner_puzzle_hash)?;

        // create action spend
        let slot = slot.map(|slot| catalog.actual_slot(slot));
        let cat_maker_args = DefaultCatMakerArgs::new(precommit_coin.asset_id.tree_hash().into());
        let action_solution = CatalogRefundActionSolution {
            // precommited_cat_maker_and_solution: PuzzleHashPuzzleAndSolution::new(
            //     cat_maker_args.curry_tree_hash().into(),
            //     ctx.curry(cat_maker_args)?,
            //     (),
            // ),
            precommited_cat_maker_and_solution: PuzzleAndSolution::new(
                ctx.curry(cat_maker_args)?,
                (),
            ),
            other_precommit_data: CatalogOtherPrecommitData::new(
                tail_hash,
                initial_inner_puzzle_hash,
                precommit_coin.refund_puzzle_hash.tree_hash().into(),
            ),
            precommit_amount: precommit_coin.coin.amount,
            neighbors: slot
                .as_ref()
                .map(|slot| slot.info.value.neighbors)
                .or(neighbors),
            slot_counter: slot.as_ref().map_or(0, |slot| slot.info.value.counter),
        };
        let action_solution = action_solution.to_clvm(ctx)?;
        let action_puzzle = self.construct_puzzle(ctx)?;

        let spent_slots = catalog.pending_spend.spent_slots.len();
        catalog.insert_action_spend(ctx, Spend::new(action_puzzle, action_solution))?;

        // if the action uses the slot, spend it
        if let Some(slot) = slot
            && catalog.pending_spend.spent_slots.len() > spent_slots
        {
            slot.spend(ctx, spender_inner_puzzle_hash)?;
        }

        Ok(secure_conditions)
    }
}
