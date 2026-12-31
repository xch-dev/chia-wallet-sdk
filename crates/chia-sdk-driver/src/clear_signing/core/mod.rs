//! Trust is a property of a path through the graph. Puzzle recognition, the signed
//! root and message matching belong to the adapters. They hand the solver only
//! normalized conditions and exact coin IDs. Interpretation cannot add edges.

mod checker;
mod ledger;
mod solver;
#[cfg(test)]
mod tests;

use chia_protocol::Bytes32;
use chia_sdk_types::Condition;
use indexmap::{IndexMap, IndexSet};

use crate::{DriverError, Facts, ParsedChild, Reveals, STEP_COST};

#[cfg(any(feature = "clear-signing-core", test))]
pub(super) use ledger::check_flows;
pub(super) use ledger::{FlowKey, asset_flow_key, check_flows_with_mints};

/// Authorizations are assigned by the recognizer. In particular, a concurrency
/// edge cannot turn an arbitrary revealed solution into a signed one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Authorization {
    /// The adapter has checked the exact signing message, or matched the vault's
    /// message to the commitment required by this coin.
    Signed,
    /// Fixed by the child's puzzle, with an independent spend assertion.
    FixedChild,
    /// An expired clawback with an independently required receiver coin.
    PushThrough,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
// Only the vault adapter creates time-dependent graph nodes.
#[cfg_attr(not(feature = "clear-signing-core"), allow(dead_code))]
pub(super) enum Guard {
    #[default]
    Always,
    Before(u64),
    After(u64),
}

#[derive(Debug)]
struct Node {
    authorization: Authorization,
    guard: Guard,
    creates: Vec<Bytes32>,
    requires: Vec<Bytes32>,
    payments: Vec<Bytes32>,
    fees: Vec<u64>,
    after: Option<u64>,
    before: Option<u64>,
    unresolved_message: bool,
    unknown: bool,
}

#[derive(Debug, Default)]
pub(super) struct SpendGraph {
    nodes: IndexMap<Bytes32, Node>,
    root: Facts,
}

/// Only the checker constructs this view. The solver's provisional results are
/// never consumed directly by accounting or by payment matching.
#[derive(Debug)]
pub(super) struct Checked {
    pub(super) order: IndexSet<Bytes32>,
    pub(super) reserved_fee: u64,
    pub(super) facts: Facts,
}

impl SpendGraph {
    pub(super) fn new(root: Facts) -> Self {
        Self {
            root,
            ..Self::default()
        }
    }

    /// Only after the adapter checks the key, signed bytes and actual output.
    pub(super) fn signed(
        &mut self,
        id: Bytes32,
        conditions: &[Condition],
        children: &[ParsedChild],
    ) -> Result<(), DriverError> {
        self.insert(
            id,
            Authorization::Signed,
            Guard::Always,
            conditions,
            children,
        )
    }

    pub(super) fn insert(
        &mut self,
        id: Bytes32,
        authorization: Authorization,
        guard: Guard,
        conditions: &[Condition],
        children: &[ParsedChild],
    ) -> Result<(), DriverError> {
        let mut node = Node {
            authorization,
            guard,
            creates: Vec::with_capacity(children.len()),
            requires: Vec::new(),
            payments: Vec::new(),
            fees: Vec::new(),
            after: None,
            before: None,
            unresolved_message: false,
            unknown: false,
        };
        for child in children {
            let coin = child.asset.coin();
            if coin.parent_coin_info != id {
                return Err(DriverError::MissingChild);
            }
            node.creates.push(coin.coin_id());
        }
        for condition in conditions {
            match condition {
                Condition::AssertConcurrentSpend(c) => node.requires.push(c.coin_id),
                Condition::AssertPuzzleAnnouncement(c) => node.payments.push(c.announcement_id),
                Condition::ReserveFee(c) => node.fees.push(c.amount),
                Condition::AssertSecondsAbsolute(c) => {
                    node.after = Some(node.after.unwrap_or(0).max(c.seconds));
                }
                Condition::AssertBeforeSecondsAbsolute(c) => {
                    node.before = Some(node.before.unwrap_or(u64::MAX).min(c.seconds));
                }
                // The vault adapter consumes its root messages separately. No
                // recognizer currently proves a further delegated message chain.
                Condition::SendMessage(_) => node.unresolved_message = true,
                Condition::Other(_) | Condition::Softfork(_) => node.unknown = true,
                _ => {}
            }
        }
        if self.nodes.insert(id, node).is_some() {
            return Err(DriverError::Custom("duplicate clear signing input".into()));
        }
        Ok(())
    }

    pub(super) fn verify(self, reveals: &mut Reveals) -> Result<Checked, DriverError> {
        // Conditions and children were charged as they were decoded. Each node
        // and edge can be visited only a constant number of times in each pass.
        for node in self.nodes.values() {
            let steps = 1
                + node.creates.len()
                + node.requires.len()
                + node.payments.len()
                + node.fees.len();
            reveals
                .budget_mut()
                .charge(STEP_COST.saturating_mul(steps as u64))?;
        }
        let proof = solver::solve(&self);
        checker::check(&self, &proof)
    }
}

/// A topologically ordered proof. The checker must find both incoming edges in
/// the already checked prefix for a fixed child. A cycle cannot justify itself.
#[derive(Debug, Clone, Copy)]
struct Step {
    id: Bytes32,
    authorization: Authorization,
    depends_on_time: bool,
}
