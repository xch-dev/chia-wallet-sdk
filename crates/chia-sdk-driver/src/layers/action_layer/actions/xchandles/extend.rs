use chia_protocol::Bytes32;
use chia_puzzle_types::offer::{NotarizedPayment, Payment};
use chia_puzzles::SETTLEMENT_PAYMENT_HASH;
use chia_sdk_types::{
    Conditions, Mod, announcement_id,
    puzzles::{
        DefaultCatMakerArgs, PuzzleAndSolution, XchandlesExtendActionArgs,
        XchandlesExtendActionSolution, XchandlesFactorPricingPuzzleArgs, XchandlesHandleSlotValue,
        XchandlesPricingSolution, XchandlesSlotNonce,
    },
};
use clvm_traits::clvm_tuple;
use clvm_utils::{ToTreeHash, TreeHash};
use clvmr::NodePtr;

use crate::{
    CostBudget, DriverError, SingletonAction, Slot, Spend, SpendContext, XchandlesConstants,
    XchandlesRegistry, XchandlesRegistryCreatedAnnouncementPrefix, ok_within_budget,
};

use super::{super::checked_add, XchandlesExtendActionLog, run_pricing_output_with_budget};

/// The `XCHandles` action that extends the registration of a handle.
///
/// Anyone can extend a handle by paying the price computed by the registry's pricing puzzle,
/// through a settlement payment to the payout puzzle hash. The handle slot is recreated with a
/// later expiration.
///
/// Use [`SingletonAction::from_constants`] to create it from a registry's constants.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct XchandlesExtendAction {
    /// The launcher id of the `XCHandles` registry.
    pub launcher_id: Bytes32,
    /// The puzzle hash that receives the registry's payments.
    pub payout_puzzle_hash: Bytes32,
}

impl ToTreeHash for XchandlesExtendAction {
    fn tree_hash(&self) -> TreeHash {
        Self::new_args(self.launcher_id, self.payout_puzzle_hash).curry_tree_hash()
    }
}

impl SingletonAction<XchandlesRegistry> for XchandlesExtendAction {
    fn from_constants(constants: &XchandlesConstants) -> Self {
        Self {
            launcher_id: constants.launcher_id,
            payout_puzzle_hash: constants.precommit_payout_puzzle_hash,
        }
    }
}

impl XchandlesExtendAction {
    /// Creates the curried arguments of the action puzzle.
    pub fn new_args(
        launcher_id: Bytes32,
        payout_puzzle_hash: Bytes32,
    ) -> XchandlesExtendActionArgs {
        XchandlesExtendActionArgs {
            offer_mod_hash: SETTLEMENT_PAYMENT_HASH.into(),
            payout_puzzle_hash,
            handle_slot_1st_curry_hash: Slot::<()>::first_curry_hash(
                launcher_id,
                XchandlesSlotNonce::HANDLE.to_u64(),
            )
            .into(),
        }
    }

    fn construct_puzzle(&self, ctx: &mut SpendContext) -> Result<NodePtr, DriverError> {
        ctx.curry(Self::new_args(self.launcher_id, self.payout_puzzle_hash))
    }

    /// Parses an action solution into an [`XchandlesExtendActionLog`].
    ///
    /// The pricing puzzle in the solution is run to compute the price and the registration
    /// time.
    ///
    /// # Errors
    ///
    /// Returns an error if the solution can't be parsed or the pricing puzzle fails.
    pub fn get_log(
        ctx: &mut SpendContext,
        solution: NodePtr,
    ) -> Result<XchandlesExtendActionLog, DriverError> {
        Self::get_log_with_budget(ctx, &mut CostBudget::for_runs(1), solution)
    }

    /// Parses an action solution like [`get_log`](Self::get_log), and charges the pricing puzzle to the budget.
    pub(crate) fn get_log_with_budget(
        ctx: &mut SpendContext,
        budget: &mut CostBudget,
        solution: NodePtr,
    ) -> Result<XchandlesExtendActionLog, DriverError> {
        // The CAT maker ignores its solution, so it can be anything
        let solution = ctx
            .extract::<XchandlesExtendActionSolution<NodePtr, NodePtr, NodePtr, NodePtr>>(
                solution,
            )?;

        // The other values are only used by the pricing puzzle, which doesn't check the buy time
        let (_, (current_expiration, (handle, _))) = ctx
            .extract::<(NodePtr, (u64, (NodePtr, NodePtr)))>(
                solution.pricing_puzzle_and_solution.solution,
            )?;
        let spent_slot = XchandlesHandleSlotValue::new(
            solution.counter,
            ctx.tree_hash(handle).into(),
            solution.neighbors.left_value,
            solution.neighbors.right_value,
            current_expiration,
            solution.rest.owner_launcher_id,
            solution.rest.resolved_launcher_id,
        );

        let (total_price, registered_time) = run_pricing_output_with_budget(
            ctx,
            budget,
            solution.pricing_puzzle_and_solution.puzzle,
            solution.pricing_puzzle_and_solution.solution,
        )?;

        let created_slot = XchandlesHandleSlotValue::new(
            checked_add(solution.counter, 1)?,
            spent_slot.handle_hash,
            solution.neighbors.left_value,
            solution.neighbors.right_value,
            checked_add(current_expiration, registered_time)?,
            solution.rest.owner_launcher_id,
            solution.rest.resolved_launcher_id,
        );

        Ok(XchandlesExtendActionLog {
            spent_slot,
            created_slot,
            total_price,
            registered_time,
        })
    }

    /// Returns the spent and created slots that can be represented, for an action that can't be
    /// parsed by [`XchandlesExtendAction::get_log`].
    #[allow(clippy::type_complexity)]
    pub(crate) fn representable_slots(
        ctx: &mut SpendContext,
        budget: &mut CostBudget,
        solution: NodePtr,
    ) -> Result<(Vec<XchandlesHandleSlotValue>, Vec<XchandlesHandleSlotValue>), DriverError> {
        let solution = ctx
            .extract::<XchandlesExtendActionSolution<NodePtr, NodePtr, NodePtr, NodePtr>>(
                solution,
            )?;
        let pricing = solution.pricing_puzzle_and_solution;
        // A handle that has expired can't be extended, so the expiration is positive
        let (_, (current_expiration, (handle, _))) =
            ctx.extract::<(NodePtr, (u64, (NodePtr, NodePtr)))>(pricing.solution)?;

        let spent_slot = XchandlesHandleSlotValue::new(
            solution.counter,
            ctx.tree_hash(handle).into(),
            solution.neighbors.left_value,
            solution.neighbors.right_value,
            current_expiration,
            solution.rest.owner_launcher_id,
            solution.rest.resolved_launcher_id,
        );

        let mut created_slot = spent_slot.with_counter(checked_add(solution.counter, 1)?);
        let expiration =
            run_pricing_output_with_budget(ctx, budget, pricing.puzzle, pricing.solution)
                .and_then(|(_, registered_time)| checked_add(current_expiration, registered_time));
        let created_slot = ok_within_budget(expiration)?.map(|expiration| {
            created_slot.expiration = expiration;
            created_slot
        });

        Ok((vec![spent_slot], Vec::from_iter(created_slot)))
    }

    /// Extends `handle` by `num_periods` registration periods in the pending spend of `registry`.
    ///
    /// The price is computed with the factor pricing puzzle
    /// ([`XchandlesFactorPricingPuzzleArgs`]) curried with `base_handle_price` and
    /// `registration_period`, and paid in the CAT with asset id `payment_asset_id`. `buy_time`
    /// is the timestamp used by the pricing puzzle.
    ///
    /// Returns a condition that asserts the registry's extend announcement, and the
    /// [`NotarizedPayment`] that must be paid to the registry's payout puzzle hash through the
    /// settlement payments puzzle, for example in an offer.
    ///
    /// # Errors
    ///
    /// Returns an error if any of the spends can't be created.
    #[allow(clippy::too_many_arguments)]
    pub fn spend(
        self,
        ctx: &mut SpendContext,
        registry: &mut XchandlesRegistry,
        handle: &str,
        slot: Slot<XchandlesHandleSlotValue>,
        payment_asset_id: Bytes32,
        base_handle_price: u64,
        registration_period: u64,
        num_periods: u64,
        buy_time: u64,
    ) -> Result<(Conditions, NotarizedPayment), DriverError> {
        let spender_inner_puzzle_hash = registry.info.inner_puzzle_hash().into();

        // spend self
        let cat_maker_puzzle_reveal = ctx.curry(DefaultCatMakerArgs::new(
            payment_asset_id.tree_hash().into(),
        ))?;
        let pricing_puzzle_reveal = ctx.curry(XchandlesFactorPricingPuzzleArgs {
            base_price: base_handle_price,
            registration_period,
        })?;

        let slot = registry.actual_handle_slot(slot);
        let action_solution = ctx.alloc(&XchandlesExtendActionSolution {
            counter: slot.info.value.counter,
            pricing_puzzle_and_solution: PuzzleAndSolution::new(
                pricing_puzzle_reveal,
                XchandlesPricingSolution {
                    buy_time,
                    current_expiration: slot.info.value.expiration,
                    handle: handle.to_string(),
                    num_periods,
                },
            ),
            neighbors: slot.info.value.neighbors,
            rest: slot.info.value.rest_data(),
            cat_maker_and_solution: PuzzleAndSolution::new(cat_maker_puzzle_reveal, ()),
        })?;
        let action_puzzle = self.construct_puzzle(ctx)?;

        registry.insert_action_spend(ctx, Spend::new(action_puzzle, action_solution))?;

        let renew_amount =
            XchandlesFactorPricingPuzzleArgs::get_price(base_handle_price, handle, num_periods);

        let notarized_payment = NotarizedPayment {
            nonce: clvm_tuple!(handle.to_string(), slot.info.value.expiration)
                .tree_hash()
                .into(),
            payments: vec![Payment::new(
                registry.info.constants.precommit_payout_puzzle_hash,
                renew_amount,
                ctx.hint(registry.info.constants.precommit_payout_puzzle_hash)?,
            )],
        };

        // spend slot
        slot.spend(ctx, spender_inner_puzzle_hash)?;

        Ok((
            Conditions::new().assert_puzzle_announcement(announcement_id(
                registry.coin.puzzle_hash,
                XchandlesRegistryCreatedAnnouncementPrefix::extend(renew_amount, handle),
            )),
            notarized_payment,
        ))
    }
}
