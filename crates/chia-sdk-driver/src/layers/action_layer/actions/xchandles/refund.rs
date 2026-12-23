use chia_protocol::Bytes32;
use chia_puzzle_types::singleton::SingletonStruct;
use chia_sdk_types::{
    Conditions, Mod, announcement_id,
    conditions::CreateCoin,
    puzzles::{
        DefaultCatMakerArgs, PrecommitSpendMode, PuzzleHashPuzzleAndSolution, SlotInfo,
        XchandlesHandleSlotValue, XchandlesOtherPrecommitData, XchandlesRefundActionArgs,
        XchandlesRefundActionSolution, XchandlesSlotNonce,
    },
};
use clvm_traits::ToClvm;
use clvm_utils::{ToTreeHash, TreeHash};
use clvmr::NodePtr;

use crate::{
    CostBudget, DriverError, PrecommitCoin, PrecommitLayer, SingletonAction, Slot, Spend,
    SpendContext, XchandlesConstants, XchandlesPrecommitValue, XchandlesRegistry,
    XchandlesRegistryCreatedAnnouncementPrefix, ok_within_budget,
};

use super::{
    XchandlesPrecommitValueLog, XchandlesRefundActionLog, parse_pricing_solution,
    run_pricing_output_with_budget,
};

/// The `XCHandles` action that refunds a [`PrecommitCoin`] that can't be used for a registration.
///
/// The precommit coin is spent in refund mode, which sends it back to its refund puzzle hash.
/// The action may also spend and recreate the slot of the precommitted handle.
///
/// Use [`SingletonAction::from_constants`] to create it from a registry's constants.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct XchandlesRefundAction {
    /// The launcher id of the `XCHandles` registry.
    pub launcher_id: Bytes32,
    /// The relative block height of the registry's precommit coins.
    pub relative_block_height: u32,
    /// The puzzle hash that receives the registry's payments.
    pub payout_puzzle_hash: Bytes32,
}

impl ToTreeHash for XchandlesRefundAction {
    fn tree_hash(&self) -> TreeHash {
        Self::new_args(
            self.launcher_id,
            self.relative_block_height,
            self.payout_puzzle_hash,
        )
        .curry_tree_hash()
    }
}

impl SingletonAction<XchandlesRegistry> for XchandlesRefundAction {
    fn from_constants(constants: &XchandlesConstants) -> Self {
        Self {
            launcher_id: constants.launcher_id,
            relative_block_height: constants.relative_block_height,
            payout_puzzle_hash: constants.precommit_payout_puzzle_hash,
        }
    }
}

impl XchandlesRefundAction {
    /// Creates the curried arguments of the action puzzle.
    pub fn new_args(
        launcher_id: Bytes32,
        relative_block_height: u32,
        payout_puzzle_hash: Bytes32,
    ) -> XchandlesRefundActionArgs {
        XchandlesRefundActionArgs {
            precommit_1st_curry_hash: PrecommitLayer::<()>::first_curry_hash(
                SingletonStruct::new(launcher_id).tree_hash().into(),
                relative_block_height,
                payout_puzzle_hash,
            )
            .into(),
            handle_slot_1st_curry_hash: Slot::<()>::first_curry_hash(
                launcher_id,
                XchandlesSlotNonce::HANDLE.to_u64(),
            )
            .into(),
        }
    }

    pub(crate) fn construct_puzzle(&self, ctx: &mut SpendContext) -> Result<NodePtr, DriverError> {
        ctx.curry(Self::new_args(
            self.launcher_id,
            self.relative_block_height,
            self.payout_puzzle_hash,
        ))
    }

    /// Parses an action solution into an [`XchandlesRefundActionLog`].
    ///
    /// The precommitted pricing puzzle in the solution is run to compute the price and the
    /// registration time. The puzzle doesn't check most of the precommit coin's value, so the parts
    /// of it that can't be parsed are `None`.
    ///
    /// `conditions` are the conditions that the action outputs. The puzzle only spends the slot in
    /// the solution if the precommit coin could otherwise be used for a registration, and barely
    /// checks it if not. So the slot is only included in the log if the conditions recreate it.
    ///
    /// # Errors
    ///
    /// Returns an error if the solution can't be parsed.
    pub fn get_log(
        ctx: &mut SpendContext,
        solution: NodePtr,
        constants: &XchandlesConstants,
        conditions: NodePtr,
    ) -> Result<XchandlesRefundActionLog, DriverError> {
        Self::get_log_with_budget(
            ctx,
            &mut CostBudget::for_runs(1),
            solution,
            constants,
            conditions,
        )
    }

    /// Parses an action solution like [`get_log`](Self::get_log), and charges the pricing puzzle to the budget.
    pub(crate) fn get_log_with_budget(
        ctx: &mut SpendContext,
        budget: &mut CostBudget,
        solution: NodePtr,
        constants: &XchandlesConstants,
        conditions: NodePtr,
    ) -> Result<XchandlesRefundActionLog, DriverError> {
        let (pricing, (cat_maker, (handle, (_precommit_amount, (slot_value, other_data))))) =
            ctx.extract::<(
                (NodePtr, (NodePtr, NodePtr)),
                (NodePtr, (NodePtr, (NodePtr, (NodePtr, NodePtr)))),
            )>(solution)?;

        // The puzzle accepts any precommit value that has a pricing puzzle which can be run
        let (pricing_puzzle_hash, (pricing_puzzle, pricing_solution)) = pricing;
        let precommit_value = ok_within_budget(Self::precommit_value(
            ctx,
            budget,
            pricing_puzzle_hash,
            pricing_solution,
            cat_maker,
            handle,
            other_data,
        ))?;
        let precommitted_price = ok_within_budget(run_pricing_output_with_budget(
            ctx,
            budget,
            pricing_puzzle,
            pricing_solution,
        ))?;

        let spent_slot = ctx
            .extract::<Option<XchandlesHandleSlotValue>>(slot_value)
            .ok()
            .flatten();
        let created_slot =
            spent_slot.and_then(|slot| Some(slot.with_counter(slot.counter.checked_add(1)?)));
        let (spent_slot, created_slot) = match created_slot {
            Some(slot) if Self::creates_slot(ctx, constants, conditions, slot)? => {
                (spent_slot, created_slot)
            }
            _ => (None, None),
        };

        Ok(XchandlesRefundActionLog {
            spent_slot,
            created_slot,
            precommit_value,
            precommitted_total_price: precommitted_price.map(|(price, _)| price),
            precommitted_registered_time: precommitted_price.map(|(_, time)| time),
        })
    }

    fn precommit_value(
        ctx: &SpendContext,
        budget: &mut CostBudget,
        pricing_puzzle_hash: NodePtr,
        pricing_solution: NodePtr,
        cat_maker: NodePtr,
        handle: NodePtr,
        other_data: NodePtr,
    ) -> Result<XchandlesPrecommitValueLog, DriverError> {
        let cat_maker = ctx.extract::<PuzzleHashPuzzleAndSolution<NodePtr, NodePtr>>(cat_maker)?;
        let other_data = ctx.extract::<XchandlesOtherPrecommitData<NodePtr>>(other_data)?;
        budget.charge_atom(ctx, handle)?;

        Ok(XchandlesPrecommitValueLog::new(
            cat_maker.puzzle_hash,
            ctx.extract(pricing_puzzle_hash)?,
            parse_pricing_solution(ctx, budget, pricing_solution)?,
            ctx.extract(handle)?,
            ctx.extract(other_data.refund_and_secret.secret).ok(),
            other_data.launcher_ids.owner_launcher_id,
            other_data.launcher_ids.resolved_launcher_id,
        ))
    }

    fn creates_slot(
        ctx: &SpendContext,
        constants: &XchandlesConstants,
        conditions: NodePtr,
        slot: XchandlesHandleSlotValue,
    ) -> Result<bool, DriverError> {
        let puzzle_hash = Slot::puzzle_hash(&SlotInfo::from_value(
            constants.launcher_id,
            XchandlesSlotNonce::HANDLE.to_u64(),
            slot,
        ))
        .into();

        Ok(ctx
            .extract::<Vec<NodePtr>>(conditions)?
            .into_iter()
            .filter_map(|condition| ctx.extract::<CreateCoin<NodePtr>>(condition).ok())
            .any(|create_coin| create_coin.puzzle_hash == puzzle_hash))
    }

    /// Refunds `precommit_coin` in the pending spend of `registry`.
    ///
    /// `precommited_pricing_puzzle_reveal` and `precommited_pricing_puzzle_solution` are the
    /// pricing puzzle and solution the precommit coin committed to.
    ///
    /// `slot` is the slot of the precommitted handle. It's required if the handle is registered and
    /// the precommit coin matches the registry's current CAT maker, one of its current pricing
    /// puzzles, and the price, in which case the action spends and recreates the slot. Otherwise,
    /// the action doesn't use the slot, and it isn't spent if provided.
    ///
    /// Returns a condition that asserts the registry's refund announcement.
    ///
    /// # Errors
    ///
    /// Returns an error if any of the spends can't be created.
    pub fn spend(
        self,
        ctx: &mut SpendContext,
        registry: &mut XchandlesRegistry,
        precommit_coin: &PrecommitCoin<XchandlesPrecommitValue>,
        precommited_pricing_puzzle_reveal: NodePtr,
        precommited_pricing_puzzle_solution: NodePtr,
        slot: Option<Slot<XchandlesHandleSlotValue>>,
    ) -> Result<Conditions, DriverError> {
        // calculate announcement
        let refund_announcement =
            XchandlesRegistryCreatedAnnouncementPrefix::refund(precommit_coin.coin.puzzle_hash);

        // spend precommit coin
        let my_inner_puzzle_hash = registry.info.inner_puzzle_hash().into();
        precommit_coin.spend(ctx, PrecommitSpendMode::REFUND, my_inner_puzzle_hash)?;

        // spend self
        let slot = slot.map(|s| registry.actual_handle_slot(s));
        let cat_maker_args = DefaultCatMakerArgs::new(precommit_coin.asset_id.tree_hash().into());
        let action_solution = XchandlesRefundActionSolution {
            precommited_pricing_puzzle_and_solution: PuzzleHashPuzzleAndSolution::new(
                ctx.tree_hash(precommited_pricing_puzzle_reveal).into(),
                precommited_pricing_puzzle_reveal,
                precommited_pricing_puzzle_solution,
            ),
            precommited_cat_maker_and_solution: PuzzleHashPuzzleAndSolution::new(
                cat_maker_args.curry_tree_hash().into(),
                ctx.curry(cat_maker_args)?,
                (),
            ),
            handle: precommit_coin.value.handle.clone(),
            precommit_amount: precommit_coin.coin.amount,
            slot_value: slot.as_ref().map(|slot| slot.info.value),
            other_precommit_data: XchandlesOtherPrecommitData::new(
                precommit_coin.value.owner_launcher_id,
                precommit_coin.value.resolved_launcher_id,
                precommit_coin.refund_puzzle_hash.tree_hash().into(),
                precommit_coin.value.secret,
            ),
        }
        .to_clvm(ctx)?;
        let action_puzzle = self.construct_puzzle(ctx)?;

        let spent_slots = registry.pending_spend.spent_handle_slots.len();
        registry.insert_action_spend(ctx, Spend::new(action_puzzle, action_solution))?;

        // if the action uses the slot, spend it
        if let Some(slot) = slot
            && registry.pending_spend.spent_handle_slots.len() > spent_slots
        {
            slot.spend(ctx, my_inner_puzzle_hash)?;
        }

        Ok(
            Conditions::new().assert_puzzle_announcement(announcement_id(
                registry.coin.puzzle_hash,
                refund_announcement,
            )),
        )
    }
}
