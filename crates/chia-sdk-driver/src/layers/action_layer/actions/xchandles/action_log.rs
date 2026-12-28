use chia_protocol::{Bytes32, Coin};
use chia_puzzle_types::singleton::SingletonArgs;
use chia_sdk_types::puzzles::{
    CompactCoinProof, PuzzleAndSolution, XchandlesHandleSlotValue, XchandlesPricingSolution,
    XchandlesUpdateSlotValue,
};
use clvm_traits::FromClvm;
use clvmr::NodePtr;

use crate::{
    CostBudget, DriverError, SpendContext, XchandlesRegistryState, decode_integer, ok_within_budget,
};

/// The revealed [`XchandlesPrecommitValue`](crate::XchandlesPrecommitValue) of a precommit coin
/// used by an `XCHandles` register, expire, or refund action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct XchandlesPrecommitValueLog {
    /// The puzzle hash of the CAT maker for the payment asset.
    pub cat_maker_hash: Bytes32,
    /// The puzzle hash of the pricing puzzle.
    pub pricing_puzzle_hash: Bytes32,
    /// The solution of the pricing puzzle, which includes the handle.
    pub pricing_solution: XchandlesPricingSolution,
    /// The handle.
    pub handle: String,
    /// The secret used to hide the handle in the precommit coin's puzzle hash, or `None` if it isn't
    /// 32 bytes long. The puzzles accept any value.
    pub secret: Option<Bytes32>,
    /// The launcher id of the singleton that owns the handle.
    pub owner_launcher_id: Bytes32,
    /// The launcher id of the singleton the handle resolves to.
    pub resolved_launcher_id: Bytes32,
}

impl XchandlesPrecommitValueLog {
    /// Creates a new [`XchandlesPrecommitValueLog`].
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        cat_maker_hash: Bytes32,
        pricing_puzzle_hash: Bytes32,
        pricing_solution: XchandlesPricingSolution,
        handle: String,
        secret: Option<Bytes32>,
        owner_launcher_id: Bytes32,
        resolved_launcher_id: Bytes32,
    ) -> Self {
        Self {
            cat_maker_hash,
            pricing_puzzle_hash,
            pricing_solution,
            handle,
            secret,
            owner_launcher_id,
            resolved_launcher_id,
        }
    }
}

#[derive(FromClvm, Debug, Clone, Copy, PartialEq, Eq)]
#[clvm(list)]
struct XchandlesPricingOutput {
    total_price: u64,
    #[clvm(rest)]
    registered_time: u64,
}

/// Parses the solution of an `XCHandles` pricing puzzle. Many actions can share a handle, so copying it is charged to
/// the budget for each one.
pub(super) fn parse_pricing_solution(
    ctx: &SpendContext,
    budget: &mut CostBudget,
    solution: NodePtr,
) -> Result<XchandlesPricingSolution, DriverError> {
    let (buy_time, (current_expiration, (handle, num_periods))) =
        ctx.extract::<(u64, (u64, (NodePtr, NodePtr)))>(solution)?;

    budget.charge_atom(ctx, handle)?;
    budget.charge_atom(ctx, num_periods)?;

    Ok(XchandlesPricingSolution {
        buy_time,
        current_expiration,
        handle: ctx.extract::<String>(handle)?,
        num_periods: decode_integer(ctx, num_periods)?,
    })
}

/// Runs an `XCHandles` pricing puzzle with `solution` and returns `(total_price, registered_time)`.
///
/// `registered_time` is the number of seconds the handle is registered for.
///
/// # Errors
///
/// Returns an error if the puzzle fails or its output can't be parsed.
pub fn run_pricing_output(
    ctx: &mut SpendContext,
    puzzle: NodePtr,
    solution: NodePtr,
) -> Result<(u64, u64), DriverError> {
    run_pricing_output_with_budget(ctx, &mut CostBudget::for_runs(1), puzzle, solution)
}

/// Runs a pricing puzzle like [`run_pricing_output`], and charges it to the budget.
pub(crate) fn run_pricing_output_with_budget(
    ctx: &mut SpendContext,
    budget: &mut CostBudget,
    puzzle: NodePtr,
    solution: NodePtr,
) -> Result<(u64, u64), DriverError> {
    let output = budget.run(ctx, puzzle, solution)?;
    let output = ctx.extract::<XchandlesPricingOutput>(output)?;
    Ok((output.total_price, output.registered_time))
}

/// Computes the expiration of a new registration, or returns [`None`] if it can't be represented.
/// The buy time can be negative, since consensus ignores a negative absolute time.
///
/// # Errors
///
/// Returns an error if running the pricing puzzle goes over the budget.
pub(super) fn new_expiration(
    ctx: &mut SpendContext,
    budget: &mut CostBudget,
    pricing: &PuzzleAndSolution<NodePtr, NodePtr>,
) -> Result<Option<u64>, DriverError> {
    let Ok((buy_time, _)) = ctx.extract::<(NodePtr, NodePtr)>(pricing.solution) else {
        return Ok(None);
    };

    budget.charge_atom(ctx, buy_time)?;
    let Ok(buy_time) = decode_integer::<i128>(ctx, buy_time) else {
        return Ok(None);
    };

    let registered_time = ok_within_budget(run_pricing_output_with_budget(
        ctx,
        budget,
        pricing.puzzle,
        pricing.solution,
    ))?
    .map(|(_, registered_time)| i128::from(registered_time));

    Ok(registered_time
        .and_then(|registered_time| buy_time.checked_add(registered_time))
        .and_then(|expiration| u64::try_from(expiration).ok()))
}

/// Computes the coin id of a singleton with launcher id `owner_launcher_id` from a
/// [`CompactCoinProof`] of it.
pub fn coin_id_from_owner_proof(proof: CompactCoinProof, owner_launcher_id: Bytes32) -> Bytes32 {
    Coin::new(
        proof.parent_coin_info,
        SingletonArgs::curry_tree_hash(owner_launcher_id, proof.inner_puzzle_hash.into()).into(),
        proof.amount,
    )
    .coin_id()
}

/// What an [`XchandlesOracleAction`](crate::XchandlesOracleAction) spend did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct XchandlesOracleActionLog {
    /// The handle slot that was spent.
    pub spent_slot: XchandlesHandleSlotValue,
    /// The recreated handle slot, which only has its counter incremented.
    pub created_slot: XchandlesHandleSlotValue,
}

impl XchandlesOracleActionLog {
    /// Appends the handle slots spent by this action to `out`.
    pub fn extend_spent_handle_slots(&self, out: &mut Vec<XchandlesHandleSlotValue>) {
        out.push(self.spent_slot);
    }

    /// Appends the handle slots created by this action to `out`.
    pub fn extend_created_handle_slots(&self, out: &mut Vec<XchandlesHandleSlotValue>) {
        out.push(self.created_slot);
    }
}

/// What an [`XchandlesExtendAction`](crate::XchandlesExtendAction) spend did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct XchandlesExtendActionLog {
    /// The handle slot that was spent.
    pub spent_slot: XchandlesHandleSlotValue,
    /// The recreated handle slot, with its expiration extended by
    /// [`registered_time`](Self::registered_time).
    pub created_slot: XchandlesHandleSlotValue,
    /// The price paid for the extension.
    pub total_price: u64,
    /// The number of seconds the registration was extended by.
    pub registered_time: u64,
}

impl XchandlesExtendActionLog {
    /// Appends the handle slots spent by this action to `out`.
    pub fn extend_spent_handle_slots(&self, out: &mut Vec<XchandlesHandleSlotValue>) {
        out.push(self.spent_slot);
    }

    /// Appends the handle slots created by this action to `out`.
    pub fn extend_created_handle_slots(&self, out: &mut Vec<XchandlesHandleSlotValue>) {
        out.push(self.created_slot);
    }
}

/// What an [`XchandlesExpireAction`](crate::XchandlesExpireAction) spend did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct XchandlesExpireActionLog {
    /// The handle slot of the expired registration.
    pub spent_slot: XchandlesHandleSlotValue,
    /// The handle slot of the new registration, with the new owner and resolved launcher ids.
    pub created_slot: XchandlesHandleSlotValue,
    /// The revealed value of the precommit coin that paid for the new registration. Its
    /// pricing puzzle hash is the registry's expired handle pricing puzzle hash.
    pub precommit_value: XchandlesPrecommitValueLog,
    /// The price paid, including the premium for recently expired handles.
    pub total_price: u64,
    /// The number of seconds the handle is registered for.
    pub registered_time: u64,
    /// The full puzzle hash of the new owner singleton.
    pub owner_full_puzzle_hash: Bytes32,
    /// The full puzzle hash of the new resolved singleton, or `None` if it's the owner.
    pub resolved_full_puzzle_hash: Option<Bytes32>,
    /// The inner puzzle hash of the new owner singleton.
    pub owner_inner_puzzle_hash: Bytes32,
    /// The inner puzzle hash of the new resolved singleton. It's `None` if it isn't 32 bytes long, since
    /// the puzzle ignores it if the resolved singleton is the owner.
    pub resolved_inner_puzzle_hash: Option<Bytes32>,
}

impl XchandlesExpireActionLog {
    /// Appends the handle slots spent by this action to `out`.
    pub fn extend_spent_handle_slots(&self, out: &mut Vec<XchandlesHandleSlotValue>) {
        out.push(self.spent_slot);
    }

    /// Appends the handle slots created by this action to `out`.
    pub fn extend_created_handle_slots(&self, out: &mut Vec<XchandlesHandleSlotValue>) {
        out.push(self.created_slot);
    }
}

/// What an [`XchandlesInitiateUpdateAction`](crate::XchandlesInitiateUpdateAction) spend did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct XchandlesInitiateUpdateActionLog {
    /// The handle slot that was spent.
    pub spent_slot: XchandlesHandleSlotValue,
    /// The recreated handle slot, which only has its counter incremented.
    pub created_handle_slot: XchandlesHandleSlotValue,
    /// The new update slot, which stores the pending owner and resolved launcher ids.
    ///
    /// It's `None` if it can't be represented, because the new launcher ids aren't 32 bytes long or the
    /// minimum height is too large.
    pub created_update_slot: Option<XchandlesUpdateSlotValue>,
    /// The coin id of the current owner singleton that initiated the update.
    pub initiator_coin_id: Bytes32,
}

impl XchandlesInitiateUpdateActionLog {
    /// Appends the handle slots spent by this action to `out`.
    pub fn extend_spent_handle_slots(&self, out: &mut Vec<XchandlesHandleSlotValue>) {
        out.push(self.spent_slot);
    }

    /// Appends the handle slots created by this action to `out`.
    pub fn extend_created_handle_slots(&self, out: &mut Vec<XchandlesHandleSlotValue>) {
        out.push(self.created_handle_slot);
    }

    /// Appends the update slots created by this action to `out`.
    pub fn extend_created_update_slots(&self, out: &mut Vec<XchandlesUpdateSlotValue>) {
        out.extend(self.created_update_slot);
    }
}

/// What an [`XchandlesExecuteUpdateAction`](crate::XchandlesExecuteUpdateAction) spend did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct XchandlesExecuteUpdateActionLog {
    /// The handle slot that was spent.
    pub spent_handle_slot: XchandlesHandleSlotValue,
    /// The update slot that was spent.
    pub spent_update_slot: XchandlesUpdateSlotValue,
    /// The recreated handle slot, with the new owner and resolved launcher ids.
    pub created_slot: XchandlesHandleSlotValue,
    /// The coin id of the current owner singleton, whose parent initiated the update.
    pub owner_coin_id: Bytes32,
    /// The full puzzle hash of the new owner singleton.
    pub owner_full_puzzle_hash: Bytes32,
    /// The full puzzle hash of the new resolved singleton, or `None` if it's the owner.
    pub resolved_full_puzzle_hash: Option<Bytes32>,
    /// The inner puzzle hash of the new owner singleton.
    pub owner_inner_puzzle_hash: Bytes32,
    /// The inner puzzle hash of the new resolved singleton.
    pub resolved_inner_puzzle_hash: Bytes32,
}

impl XchandlesExecuteUpdateActionLog {
    /// Appends the handle slots spent by this action to `out`.
    pub fn extend_spent_handle_slots(&self, out: &mut Vec<XchandlesHandleSlotValue>) {
        out.push(self.spent_handle_slot);
    }

    /// Appends the update slots spent by this action to `out`.
    pub fn extend_spent_update_slots(&self, out: &mut Vec<XchandlesUpdateSlotValue>) {
        out.push(self.spent_update_slot);
    }

    /// Appends the handle slots created by this action to `out`.
    pub fn extend_created_handle_slots(&self, out: &mut Vec<XchandlesHandleSlotValue>) {
        out.push(self.created_slot);
    }
}

/// What an [`XchandlesRefundAction`](crate::XchandlesRefundAction) spend did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct XchandlesRefundActionLog {
    /// The handle slot spent by the refund, if any.
    ///
    /// It's only set if the precommit coin could otherwise be used for a registration. If not, the
    /// refund doesn't spend a slot, even if its solution has one. It's also `None` if the refund spends
    /// a slot that can't be represented, such as one with a negative expiration.
    pub spent_slot: Option<XchandlesHandleSlotValue>,
    /// The recreated handle slot, which is [`spent_slot`](Self::spent_slot) with its counter
    /// incremented.
    pub created_slot: Option<XchandlesHandleSlotValue>,
    /// The revealed value of the refunded precommit coin.
    ///
    /// The puzzle doesn't need it to be a valid registration, so this is `None` if it can't be
    /// parsed, for example if the handle isn't valid UTF-8 or the pricing solution is for another
    /// pricing puzzle.
    pub precommit_value: Option<XchandlesPrecommitValueLog>,
    /// The price computed by the precommitted pricing puzzle and solution, or `None` if the output of
    /// the puzzle isn't a price and a registration time.
    pub precommitted_total_price: Option<u64>,
    /// The registration time computed by the precommitted pricing puzzle and solution, or `None` if
    /// the output of the puzzle isn't a price and a registration time.
    pub precommitted_registered_time: Option<u64>,
}

impl XchandlesRefundActionLog {
    /// Appends the handle slots spent by this action to `out`.
    pub fn extend_spent_handle_slots(&self, out: &mut Vec<XchandlesHandleSlotValue>) {
        if let Some(slot) = self.spent_slot {
            out.push(slot);
        }
    }

    /// Appends the handle slots created by this action to `out`.
    pub fn extend_created_handle_slots(&self, out: &mut Vec<XchandlesHandleSlotValue>) {
        if let Some(slot) = self.created_slot {
            out.push(slot);
        }
    }
}

/// What an [`XchandlesRegisterAction`](crate::XchandlesRegisterAction) spend did.
///
/// The registry stores handle hashes as a sorted linked list of slots. Registering a handle
/// spends its two neighbors and recreates them pointing to a new slot between them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct XchandlesRegisterActionLog {
    /// The slot to the left of the new handle, before the spend.
    pub spent_left_slot: XchandlesHandleSlotValue,
    /// The slot to the right of the new handle, before the spend.
    pub spent_right_slot: XchandlesHandleSlotValue,
    /// The left slot after the spend, whose right neighbor is the new handle.
    pub created_left_slot: XchandlesHandleSlotValue,
    /// The new slot for the registered handle.
    pub created_handle_slot: XchandlesHandleSlotValue,
    /// The right slot after the spend, whose left neighbor is the new handle.
    pub created_right_slot: XchandlesHandleSlotValue,
    /// The revealed value of the precommit coin, including the handle, secret, and pricing.
    pub precommit_value: XchandlesPrecommitValueLog,
    /// The price paid for the registration.
    pub total_price: u64,
    /// The number of seconds the handle is registered for.
    pub registered_time: u64,
    /// The full puzzle hash of the owner singleton.
    pub owner_full_puzzle_hash: Bytes32,
    /// The full puzzle hash of the resolved singleton, or `None` if it's the owner.
    pub resolved_full_puzzle_hash: Option<Bytes32>,
    /// The inner puzzle hash of the owner singleton.
    pub owner_inner_puzzle_hash: Bytes32,
    /// The inner puzzle hash of the resolved singleton.
    pub resolved_inner_puzzle_hash: Bytes32,
}

impl XchandlesRegisterActionLog {
    /// Appends the handle slots spent by this action to `out`.
    pub fn extend_spent_handle_slots(&self, out: &mut Vec<XchandlesHandleSlotValue>) {
        out.push(self.spent_left_slot);
        out.push(self.spent_right_slot);
    }

    /// Appends the handle slots created by this action to `out`.
    pub fn extend_created_handle_slots(&self, out: &mut Vec<XchandlesHandleSlotValue>) {
        out.push(self.created_left_slot);
        out.push(self.created_handle_slot);
        out.push(self.created_right_slot);
    }
}

/// What a [`DelegatedStateAction`](crate::DelegatedStateAction) spend of the `XCHandles` registry
/// did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct XchandlesDelegatedStateActionLog {
    /// The registry state before the action.
    pub old_state: XchandlesRegistryState,
    /// The registry state set by the price singleton.
    pub new_state: XchandlesRegistryState,
}

impl XchandlesDelegatedStateActionLog {}

/// An `XCHandles` registry action that was valid, but whose values can't be represented by the types
/// that the SDK uses.
///
/// For example, the puzzles don't limit times to the range of a [`u64`], so the buy time or the
/// expiration of a handle can be outside of it.
///
/// The handle slots that can be represented are still reported, and so are the rest of the spend and
/// the registry's state. The update slots of such a handle are left out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct XchandlesUnparsedActionLog {
    /// The puzzle hash of the action.
    pub action_puzzle_hash: Bytes32,
    /// Why the action couldn't be parsed.
    pub error: String,
    /// The handle slots that were spent, except for those that can't be represented.
    pub spent_handle_slots: Vec<XchandlesHandleSlotValue>,
    /// The handle slots that were created, except for those that can't be represented.
    pub created_handle_slots: Vec<XchandlesHandleSlotValue>,
}

/// A parsed action from an `XCHandles` registry spend.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(clippy::large_enum_variant)]
pub enum XchandlesActionLog {
    /// An [`XchandlesOracleAction`](crate::XchandlesOracleAction).
    Oracle(XchandlesOracleActionLog),
    /// An [`XchandlesExtendAction`](crate::XchandlesExtendAction).
    Extend(XchandlesExtendActionLog),
    /// An [`XchandlesExpireAction`](crate::XchandlesExpireAction).
    Expire(XchandlesExpireActionLog),
    /// An [`XchandlesInitiateUpdateAction`](crate::XchandlesInitiateUpdateAction).
    InitiateUpdate(XchandlesInitiateUpdateActionLog),
    /// An [`XchandlesExecuteUpdateAction`](crate::XchandlesExecuteUpdateAction).
    ExecuteUpdate(XchandlesExecuteUpdateActionLog),
    /// An [`XchandlesRefundAction`](crate::XchandlesRefundAction).
    Refund(XchandlesRefundActionLog),
    /// An [`XchandlesRegisterAction`](crate::XchandlesRegisterAction).
    Register(XchandlesRegisterActionLog),
    /// A [`DelegatedStateAction`](crate::DelegatedStateAction).
    DelegatedState(XchandlesDelegatedStateActionLog),
    /// A valid action that couldn't be parsed.
    Unparsed(XchandlesUnparsedActionLog),
}

impl XchandlesActionLog {
    /// Appends the handle slots spent by this action to `out`.
    pub fn extend_spent_handle_slots(&self, out: &mut Vec<XchandlesHandleSlotValue>) {
        match self {
            Self::Oracle(log) => log.extend_spent_handle_slots(out),
            Self::Extend(log) => log.extend_spent_handle_slots(out),
            Self::Expire(log) => log.extend_spent_handle_slots(out),
            Self::InitiateUpdate(log) => log.extend_spent_handle_slots(out),
            Self::ExecuteUpdate(log) => log.extend_spent_handle_slots(out),
            Self::Refund(log) => log.extend_spent_handle_slots(out),
            Self::Register(log) => log.extend_spent_handle_slots(out),
            Self::Unparsed(log) => out.extend(&log.spent_handle_slots),
            Self::DelegatedState(_) => {}
        }
    }

    /// Appends the handle slots created by this action to `out`.
    pub fn extend_created_handle_slots(&self, out: &mut Vec<XchandlesHandleSlotValue>) {
        match self {
            Self::Oracle(log) => log.extend_created_handle_slots(out),
            Self::Extend(log) => log.extend_created_handle_slots(out),
            Self::Expire(log) => log.extend_created_handle_slots(out),
            Self::InitiateUpdate(log) => log.extend_created_handle_slots(out),
            Self::ExecuteUpdate(log) => log.extend_created_handle_slots(out),
            Self::Refund(log) => log.extend_created_handle_slots(out),
            Self::Register(log) => log.extend_created_handle_slots(out),
            Self::Unparsed(log) => out.extend(&log.created_handle_slots),
            Self::DelegatedState(_) => {}
        }
    }

    /// Appends the update slots spent by this action to `out`.
    pub fn extend_spent_update_slots(&self, out: &mut Vec<XchandlesUpdateSlotValue>) {
        if let Self::ExecuteUpdate(log) = self {
            log.extend_spent_update_slots(out);
        }
    }

    /// Appends the update slots created by this action to `out`.
    pub fn extend_created_update_slots(&self, out: &mut Vec<XchandlesUpdateSlotValue>) {
        if let Self::InitiateUpdate(log) = self {
            log.extend_created_update_slots(out);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The numbers that can have any size are charged for before they're parsed, as well as the handle.
    #[test]
    fn test_pricing_values_are_charged() -> anyhow::Result<()> {
        let ctx = &mut SpendContext::new();
        let large = ctx.new_atom(&[&[0; 1000], &[1][..]].concat())?;

        let max_cost = CostBudget::for_runs(1).remaining();
        let mut budget = CostBudget::for_runs(1);
        budget.charge_atom(ctx, large)?;
        let large_cost = max_cost - budget.remaining();

        let handle = "a".repeat(1001);
        let solution = ctx.alloc(&(1, (2, (handle.as_str(), large))))?;
        let mut budget = CostBudget::for_runs(1);
        let pricing_solution = parse_pricing_solution(ctx, &mut budget, solution)?;
        assert_eq!(pricing_solution.handle, handle);
        assert_eq!(pricing_solution.num_periods, 1);
        assert_eq!(max_cost - budget.remaining(), 2 * large_cost);

        // (q 5 . 6)
        let puzzle = ctx.alloc(&(1, (5, 6)))?;
        let mut expiration_and_cost = |buy_time: NodePtr| -> Result<_, DriverError> {
            let solution = ctx.alloc(&(buy_time, NodePtr::NIL))?;
            let mut budget = CostBudget::for_runs(1);
            let pricing = PuzzleAndSolution::new(puzzle, solution);
            let expiration = new_expiration(ctx, &mut budget, &pricing)?;
            Ok((expiration, max_cost - budget.remaining()))
        };
        let (expiration, cost) = expiration_and_cost(large)?;
        assert_eq!(expiration, Some(7));
        assert!(cost > large_cost);

        let (expiration, small_cost) = expiration_and_cost(NodePtr::NIL)?;
        assert_eq!(expiration, Some(6));
        assert!(small_cost < large_cost);

        Ok(())
    }
}
