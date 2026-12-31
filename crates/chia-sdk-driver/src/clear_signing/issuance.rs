use chia_protocol::{Bytes, Bytes32};
use chia_sdk_types::{Condition, Mod, puzzles::EverythingWithSingletonTailArgs, tree_hash_ptr};
use clvm_traits::{FromClvm, ToClvm};
use clvmr::{Allocator, NodePtr};

use crate::{CostBudget, CurriedPuzzle, DriverError};

/// A CAT TAIL run by a verified spend, which issues or melts some of the CAT.
#[derive(Debug, Clone)]
pub struct Issuance {
    /// The id of the CAT coin whose spend runs the TAIL.
    pub coin_id: Bytes32,
    /// The tree hash of the TAIL program. Only issuances whose asset id matches the spent CAT affect the
    /// [`AssetFlow`](crate::AssetFlow)s.
    pub asset_id: Bytes32,
    /// The extra delta of the CAT ring. A positive value issues that much of the CAT, and a negative value melts
    /// it into XCH.
    ///
    /// This comes from the spend's solution, so it can only be trusted if [`verified`](Self::verified) is true.
    pub extra_delta: i64,
    /// The kind of TAIL, if it's recognized.
    pub kind: IssuanceKind,
    /// Whether the extra delta was authorized by a message from the vault, to a CAT whose TAIL is an everything
    /// with singleton TAIL of the vault itself (for a controlled vault, the controlled vault that sends the message).
    /// If not, the extra delta may be different when the transaction is included in a block, so it should not be
    /// relied on. It's also not verified if the spend isn't bound to the vault's message (see
    /// [`CustodyInfo::is_message_bound`](crate::CustodyInfo::is_message_bound)), since another spend path could receive
    /// the message instead without running the TAIL.
    ///
    /// A revocable CAT's other path could also receive the message without running the TAIL, so its issuance is only
    /// verified if both of its paths are the vault's, or if every spend of the coin must run the TAIL. See
    /// [`parse_vault_transaction`](crate::parse_vault_transaction).
    pub verified: bool,
}

/// The kind of TAIL run by an [`Issuance`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IssuanceKind {
    /// An everything with singleton TAIL, which requires the singleton to send a message that commits to the
    /// extra delta.
    EverythingWithSingleton {
        /// The hash of the singleton struct of the singleton that controls issuance.
        singleton_struct_hash: Bytes32,
        /// The nonce, which allows one singleton to control more than one CAT.
        nonce: Bytes,
    },
    /// Any other TAIL.
    Unknown,
}

/// A `RUN_CAT_TAIL` condition, as parsed by [`parse_run_cat_tail`].
#[derive(Debug, Clone)]
pub struct RunCatTailInvocation {
    /// The tree hash of the TAIL program.
    pub asset_id: Bytes32,
    /// The kind of TAIL.
    pub kind: IssuanceKind,
}

/// Parses the `RUN_CAT_TAIL` condition in the list, if there is one.
///
/// The CAT puzzle treats every `CREATE_COIN` with the amount `-113` as a TAIL reveal, and runs the last one. So more
/// than one, or a `MELT_SINGLETON` (which has the same amount), returns [`DriverError::InvalidTailReveal`]. A TAIL
/// that's too large to be revealed in a block returns [`DriverError::CostBudgetExceeded`].
pub fn parse_run_cat_tail(
    allocator: &Allocator,
    conditions: &[Condition],
) -> Result<Option<RunCatTailInvocation>, DriverError> {
    let mut run_cat_tail = None;

    for condition in conditions {
        match condition {
            Condition::RunCatTail(_) if run_cat_tail.is_some() => {
                return Err(DriverError::InvalidTailReveal);
            }
            Condition::RunCatTail(condition) => run_cat_tail = Some(condition),
            Condition::MeltSingleton(_) => return Err(DriverError::InvalidTailReveal),
            _ => {}
        }
    }

    let Some(run_cat_tail) = run_cat_tail else {
        return Ok(None);
    };

    CostBudget::for_runs(1).charge_tree(allocator, run_cat_tail.program)?;

    let asset_id = tree_hash_ptr(allocator, run_cat_tail.program).into();
    let kind = classify_tail(allocator, run_cat_tail.program)?;

    Ok(Some(RunCatTailInvocation { asset_id, kind }))
}

fn classify_tail(allocator: &Allocator, tail: NodePtr) -> Result<IssuanceKind, DriverError> {
    let Some(curried) = CurriedPuzzle::parse(allocator, tail) else {
        return Ok(IssuanceKind::Unknown);
    };

    if curried.mod_hash != EverythingWithSingletonTailArgs::mod_hash() {
        return Ok(IssuanceKind::Unknown);
    }

    let args = EverythingWithSingletonTailArgs::from_clvm(allocator, curried.args)?;

    Ok(IssuanceKind::EverythingWithSingleton {
        singleton_struct_hash: args.singleton_struct_hash,
        nonce: args.nonce,
    })
}

/// The message that a vault sends to authorize a CAT issuance with an everything with singleton TAIL, which is the
/// CLVM atom encoding of the extra delta.
pub fn get_extra_delta_message(extra_delta: i64) -> Bytes {
    let mut allocator = Allocator::new();
    let ptr = extra_delta.to_clvm(&mut allocator).unwrap();
    allocator.atom(ptr).as_ref().to_vec().into()
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use crate::cost_budget::shared_tree;

    use super::*;

    #[rstest]
    #[case::two_tail_reveals(vec![
        Condition::run_cat_tail(None, NodePtr::NIL, NodePtr::NIL),
        Condition::run_cat_tail(None, NodePtr::NIL, NodePtr::NIL),
    ])]
    #[case::melt(vec![Condition::melt_singleton(None)])]
    #[case::tail_reveal_and_melt(vec![
        Condition::run_cat_tail(None, NodePtr::NIL, NodePtr::NIL),
        Condition::melt_singleton(None),
    ])]
    fn test_invalid_tail_reveal(#[case] conditions: Vec<Condition>) {
        let allocator = Allocator::new();

        assert!(matches!(
            parse_run_cat_tail(&allocator, &conditions),
            Err(DriverError::InvalidTailReveal)
        ));
    }

    #[test]
    fn test_tail_reveal_with_shared_nodes() {
        let mut allocator = Allocator::new();
        let program = shared_tree(&mut allocator, 1000);
        let conditions = [Condition::run_cat_tail(None, program, NodePtr::NIL)];

        assert!(matches!(
            parse_run_cat_tail(&allocator, &conditions),
            Err(DriverError::CostBudgetExceeded)
        ));
    }
}
