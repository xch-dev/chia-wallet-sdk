use chia_consensus::{
    conditions::parse_args,
    flags::ConsensusFlags,
    opcodes::parse_opcode,
    validation_error::{ErrorCode, ValidationErr},
};
use chia_sdk_types::Condition;
use clvm_traits::{FromClvm, match_quote};
use clvmr::{Allocator, NodePtr};

use crate::{CostBudget, DriverError, Spend};

/// Extracts the conditions of a delegated spend whose puzzle is a quoted list of conditions, or returns
/// [`DriverError::InvalidDelegatedSpendFormat`]. The solution is ignored.
///
/// A delegated spend can technically be any puzzle and solution. The puzzle is the only
/// thing that gets signed, so the solution allows malleability in behavior if needed.
/// However, for the purposes of clear signing, we don't *want* malleability. We want the
/// conditions that are output to be static. So in lieu of needing this flexibility in the
/// future, we extract out the standard quoted conditions format rather than running the
/// delegated spend to get its output. This ensures that the conditions are a fixed list.
///
/// A condition with a known consensus opcode that doesn't parse as its [`Condition`] variant is also
/// [`DriverError::InvalidDelegatedSpendFormat`], since it would otherwise be ignored. So is one with arguments that the
/// mempool rejects by default, such as an extra one, or a list of them that doesn't end in nil. The exception is a
/// message that's too long, which makes the transaction invalid.
pub fn parse_delegated_spend(
    allocator: &Allocator,
    delegated_spend: Spend,
) -> Result<Vec<Condition>, DriverError> {
    parse_delegated_spend_with_budget(allocator, delegated_spend, &mut CostBudget::unmetered())
}

/// Like [`parse_delegated_spend`], but charges the budget for parsing the conditions first.
pub(crate) fn parse_delegated_spend_with_budget(
    allocator: &Allocator,
    delegated_spend: Spend,
    budget: &mut CostBudget,
) -> Result<Vec<Condition>, DriverError> {
    let (_, conditions) = <match_quote!(NodePtr)>::from_clvm(allocator, delegated_spend.puzzle)
        .map_err(|_| DriverError::InvalidDelegatedSpendFormat)?;

    budget.charge_conditions(allocator, conditions)?;
    parse_conditions(allocator, conditions).ok_or(DriverError::InvalidDelegatedSpendFormat)
}

/// Parses a list of conditions for clear signing, or returns [`None`] if any of them would be
/// misunderstood.
///
/// A condition that doesn't match any other variant is kept as [`Condition::Other`] and is otherwise
/// ignored, which is only safe if consensus ignores it too. So a condition with a known consensus
/// opcode must parse as its variant. This rejects anything that only looks like a known condition,
/// such as a negative `CREATE_COIN` amount other than the canonical `-113`, or a `-113` output whose
/// puzzle hash isn't nil or 32 bytes (which only the singleton and CAT puzzles understand). Consensus
/// would reject most of these anyways, and refusing the rest is always safe.
///
/// The arguments of a known condition must also be accepted by consensus itself, without any that are extra and ending
/// in nil. The mempool requires this by default, so nothing else can normally be confirmed. This isn't checked for
/// melts and TAIL reveals, which consensus never sees, and messages that are too long are let through.
///
/// Two byte opcodes (and one byte opcodes that consensus doesn't know) are unknown conditions, which
/// consensus ignores apart from their cost.
pub(crate) fn parse_conditions(
    allocator: &Allocator,
    conditions: NodePtr,
) -> Option<Vec<Condition>> {
    Vec::<NodePtr>::from_clvm(allocator, conditions)
        .ok()?
        .into_iter()
        .map(|condition| parse_condition(allocator, condition))
        .collect()
}

fn parse_condition(allocator: &Allocator, ptr: NodePtr) -> Option<Condition> {
    let condition = Condition::from_clvm(allocator, ptr).ok()?;
    let (opcode, args) = <(NodePtr, NodePtr)>::from_clvm(allocator, ptr).ok()?;

    let Some(opcode) = parse_opcode(allocator, opcode, ConsensusFlags::empty())
        .filter(|&opcode| u8::try_from(opcode).is_ok())
    else {
        return Some(condition);
    };

    let is_understood = match condition {
        Condition::Other(_) => false,
        // These have the CREATE_COIN opcode, but the singleton and CAT puzzles remove them before consensus.
        Condition::MeltSingleton(_) | Condition::RunCatTail(_) => true,
        _ => match parse_args(allocator, args, opcode, ConsensusFlags::STRICT_ARGS_COUNT) {
            Ok(_) => true,
            // Consensus always rejects a message that's too long, so it can't be misunderstood. It's let through because
            // a vault message envelope has its own error for it.
            Err(ValidationErr::Err(ErrorCode::InvalidMessage)) => {
                Vec::<NodePtr>::from_clvm(allocator, args).is_ok()
            }
            Err(_) => false,
        },
    };

    is_understood.then_some(condition)
}

#[cfg(test)]
mod tests {
    use anyhow::Result;
    use chia_sdk_test::BlsPair;
    use chia_sdk_types::Conditions;

    use crate::{SpendContext, SpendWithConditions, StandardLayer};

    use super::*;

    #[test]
    fn test_clear_signing_delegated_spend() -> Result<()> {
        let mut ctx = SpendContext::new();

        let pair = BlsPair::new(1337);
        let spend =
            StandardLayer::new(pair.pk).spend_with_conditions(&mut ctx, Conditions::new())?;

        let result = parse_delegated_spend(&ctx, spend);

        assert!(matches!(
            result,
            Err(DriverError::InvalidDelegatedSpendFormat)
        ));

        Ok(())
    }
}
