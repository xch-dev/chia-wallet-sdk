//! Adapter from vault puzzle recognition to the common spend graph. Only
//! commitments from the signed vault may supply direct roots.

use std::collections::HashMap;

use chia_protocol::Bytes32;
use chia_puzzle_types::singleton::SingletonStruct;
use clvm_utils::ToTreeHash;
use clvmr::NodePtr;

use super::{Candidates, Resolution, VaultMessages, recognize_spend};
use crate::clear_signing::{
    core::{Authorization, Guard, SpendGraph},
    revocable::is_replaceable_revocable,
};
use crate::{
    ClawbackPath, CustodyInfo, DriverError, Facts, Reveals, STEP_COST, Spend, SpendContext,
    parse_delegated_spend,
};

pub(super) fn resolve(
    reveals: &mut Reveals,
    ctx: &mut SpendContext,
    inputs: Candidates<'_>,
    errors: &mut HashMap<Bytes32, DriverError>,
    facts: Facts,
) -> Result<Resolution, DriverError> {
    let Candidates {
        mut parsed_spends,
        messages_by_coin,
        launcher_id,
        options,
        p2_puzzle_hashes,
    } = inputs;
    let mut graph = SpendGraph::new(facts);
    let singleton_struct_hash = SingletonStruct::new(launcher_id).tree_hash().into();
    let mut candidates = HashMap::new();

    // Retain the signed order for direct messages. Resolve all other ties by
    // coin ID, independently of reveal order or HashMap iteration order.
    let mut others: Vec<_> = parsed_spends
        .keys()
        .copied()
        .filter(|id| !messages_by_coin.contains_key(id))
        .collect();
    others.sort_unstable();
    let count = reveals.coin_spends().count() as u64;
    reveals
        .budget_mut()
        .charge(STEP_COST.saturating_mul(count))?;
    for id in messages_by_coin.keys().copied().chain(others) {
        let Some(mut parsed) = parsed_spends.remove(&id) else {
            return Err(errors.remove(&id).unwrap_or(DriverError::MissingSpend));
        };
        let messages = messages_by_coin.get(&id);
        let spend = *reveals.coin_spend(id).ok_or(DriverError::MissingSpend)?;
        let guard = match parsed.clawback {
            None => Guard::Always,
            Some(info) if info.path == ClawbackPath::Sender => Guard::Before(info.clawback.seconds),
            Some(info) => Guard::After(info.clawback.seconds),
        };
        let authorization = if messages.is_some() {
            if !options.allow_unbound_p2_conditions_or_singleton_spends
                && parsed.custody.as_ref().is_some_and(CustodyInfo::is_unbound)
            {
                return Err(DriverError::UnboundP2ConditionsOrSingletonSpend);
            }
            Authorization::Signed
        } else if let Some(info) = parsed.clawback
            && info.path == ClawbackPath::PushThrough
            && info.clawback.amount == spend.coin.amount
        {
            // Reconstruct the output from the puzzle commitment. The solution
            // supplied for a permissionless path is never a source of facts.
            let path = ctx.alloc(&info.clawback.push_through_path())?;
            let conditions = parse_delegated_spend(ctx, Spend::new(path, NodePtr::NIL))?;
            parsed.custody = Some(CustodyInfo::DelegatedConditions(conditions));
            Authorization::PushThrough
        } else {
            // A receiver could be replaced by a push-through. Arbitrary puzzles
            // and an asserted external coin do not prove any particular outputs.
            if parsed.custody.is_none() || matches!(guard, Guard::After(_)) {
                continue;
            }
            Authorization::FixedChild
        };

        let mut issuances = Vec::new();
        let matched = recognize_spend(
            reveals,
            ctx,
            spend,
            parsed,
            VaultMessages {
                messages: messages.map_or(&[], Vec::as_slice),
                singleton_struct_hash,
                p2_puzzle_hashes,
            },
            &mut issuances,
        );
        let verified = match matched {
            Ok(Some(verified)) => verified,
            Ok(None) => return Err(DriverError::InvalidLinkedCustody),
            Err(
                error @ (DriverError::CostBudgetExceeded
                | DriverError::FailedPuzzleUsedUpCostBudget),
            ) => return Err(error),
            Err(error) if messages.is_none() => {
                errors.insert(id, error);
                continue;
            }
            Err(error) => return Err(error),
        };

        // Compatibility reports these conditional spends for review. They must
        // contribute no edges, time guards, payment assertions or reserved fees.
        let conditional = verified.custody.is_unbound()
            || is_replaceable_revocable(
                &verified.asset,
                verified.clawback,
                &verified.custody,
                p2_puzzle_hashes,
            );
        let (conditions, children) = if conditional {
            (&[][..], &[][..])
        } else {
            (verified.custody.conditions(), verified.children.as_slice())
        };
        if authorization == Authorization::Signed && guard == Guard::Always {
            graph.signed(id, conditions, children)?;
        } else {
            graph.insert(id, authorization, guard, conditions, children)?;
        }
        candidates.insert(id, (verified, issuances));
    }

    let checked = graph.verify(reveals)?;
    let mut facts = checked.facts;
    for announcement in checked.announcements {
        facts.assert_puzzle_announcement(announcement);
    }
    debug_assert_eq!(facts.reserved_fees(), u128::from(checked.reserved_fee));
    let mut verified_spends = Vec::with_capacity(checked.order.len());
    let mut issuances = Vec::new();
    // Keep the signed message order first. Follow it with the fixed children
    // in dependency order, even when their IDs sort before their parents.
    for id in messages_by_coin.keys().chain(
        checked
            .order
            .iter()
            .filter(|id| !messages_by_coin.contains_key(*id)),
    ) {
        let (spend, issues) = candidates.remove(id).ok_or(DriverError::MissingSpend)?;
        verified_spends.push(spend);
        issuances.extend(issues);
    }
    Ok(Resolution {
        verified_spends,
        issuances,
        facts,
    })
}
