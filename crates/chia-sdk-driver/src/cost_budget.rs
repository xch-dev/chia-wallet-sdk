use chia_sdk_types::{run_puzzle, run_puzzle_with_cost};
use clvmr::{Allocator, NodePtr, SExp, error::EvalErr, reduction::Reduction};

use crate::DriverError;

/// The cost charged for a step of parsing that isn't CLVM but is repeated in proportion to untrusted input, which is
/// about what CLVM charges to hash a pair with `sha256`. It's charged for each node of a value that's walked by
/// [`CostBudget::charge_tree`], and by clear signing for each hash and coin visit that the revealed spends can
/// multiply.
pub(crate) const STEP_COST: u64 = 500;

/// The cost charged for each byte of an atom that's walked by [`CostBudget::charge_tree`], which is what CLVM charges
/// per byte hashed with `sha256`.
pub(crate) const TREE_ATOM_BYTE_COST: u64 = 2;

/// The CLVM cost left for parsing untrusted spends, shared by every puzzle that's run while parsing them. Running a
/// puzzle draws its cost from the budget, so a transaction can't make parsing do more work in total than the budget
/// allows, no matter how many spends it reveals.
///
/// Values that come from outside (rather than from deserializing bytes) and the outputs of puzzles can share nodes,
/// so a small value can stand for a tree that's exponentially larger. Hashing or walking such a value would take
/// exponential time, so [`charge_tree`](Self::charge_tree) charges for every node as it would be visited, and fails
/// once the budget runs out.
///
/// An [`unmetered`](Self::unmetered) budget runs each puzzle with the cost limit of a block, like
/// [`run_puzzle`](chia_sdk_types::run_puzzle), and doesn't charge anything. It's used by the public helpers that don't
/// take a budget, so that their behavior doesn't change.
///
/// A puzzle that fails uses up the rest of the budget, since its cost isn't known. Errors after that are
/// [`DriverError::FailedPuzzleUsedUpCostBudget`] rather than [`DriverError::CostBudgetExceeded`], so that raising the
/// budget isn't suggested as the fix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CostBudget {
    remaining: Option<u64>,
    used_up_by_failure: bool,
}

impl CostBudget {
    /// Creates a budget with the given total cost.
    pub(crate) fn new(max_cost: u64) -> Self {
        Self {
            remaining: Some(max_cost),
            used_up_by_failure: false,
        }
    }

    /// Creates a budget that doesn't limit the total cost.
    pub(crate) fn unmetered() -> Self {
        Self {
            remaining: None,
            used_up_by_failure: false,
        }
    }

    /// The cost that's left, or [`None`] if the budget is unmetered.
    #[cfg(test)]
    pub(crate) fn remaining(&self) -> Option<u64> {
        self.remaining
    }

    /// Charges the cost to the budget, or returns [`DriverError::CostBudgetExceeded`] (and uses up what's left) if
    /// it's more than what's left.
    pub(crate) fn charge(&mut self, cost: u64) -> Result<(), DriverError> {
        let Some(remaining) = self.remaining else {
            return Ok(());
        };

        if let Some(remaining) = remaining.checked_sub(cost) {
            self.remaining = Some(remaining);
            Ok(())
        } else {
            Err(self.exceeded())
        }
    }

    /// Uses up what's left of the budget, and returns the error for running out of it.
    fn exceeded(&mut self) -> DriverError {
        self.remaining = Some(0);

        if self.used_up_by_failure {
            DriverError::FailedPuzzleUsedUpCostBudget
        } else {
            DriverError::CostBudgetExceeded
        }
    }

    /// Runs a puzzle with what's left of the budget as its cost limit, charges its cost, and charges for walking its
    /// output with [`charge_tree`](Self::charge_tree).
    ///
    /// If the puzzle fails, its cost isn't known, so the rest of the budget is used up. Otherwise, a puzzle that burns
    /// almost all of the budget before raising an error could be revealed again and again. A failing puzzle makes the
    /// transaction invalid anyways. If it fails because it ran out of budget, [`DriverError::CostBudgetExceeded`] is
    /// returned rather than the CLVM error, and otherwise the CLVM error is returned.
    pub(crate) fn run(
        &mut self,
        allocator: &mut Allocator,
        puzzle: NodePtr,
        solution: NodePtr,
    ) -> Result<NodePtr, DriverError> {
        let Some(remaining) = self.remaining else {
            return Ok(run_puzzle(allocator, puzzle, solution)?);
        };

        // A maximum cost of 0 means that there's no limit, so it must not be passed to CLVM.
        if remaining == 0 {
            return Err(self.exceeded());
        }

        match run_puzzle_with_cost(allocator, puzzle, solution, remaining, false) {
            Ok(Reduction(cost, output)) => {
                self.charge(cost)?;
                self.charge_tree(allocator, output)?;
                Ok(output)
            }
            Err(EvalErr::CostExceeded) => Err(self.exceeded()),
            Err(error) => {
                self.remaining = Some(0);
                self.used_up_by_failure = true;
                Err(DriverError::Eval(error))
            }
        }
    }

    /// Charges for every node of the value, counting a node that's shared by several parents once for each time it's
    /// reached (so a value with shared nodes costs as much as the tree it stands for). Each node costs
    /// [`STEP_COST`], plus [`TREE_ATOM_BYTE_COST`] per byte of an atom.
    ///
    /// Returns [`DriverError::CostBudgetExceeded`] as soon as the budget runs out, so the time it takes is bounded by
    /// the budget rather than by the size of the tree.
    pub(crate) fn charge_tree(
        &mut self,
        allocator: &Allocator,
        node: NodePtr,
    ) -> Result<(), DriverError> {
        let Some(remaining) = self.remaining else {
            return Ok(());
        };

        let mut cost: u64 = 0;
        let mut stack = vec![node];

        while let Some(node) = stack.pop() {
            cost = cost.saturating_add(STEP_COST);

            match allocator.sexp(node) {
                SExp::Pair(first, rest) => {
                    stack.push(rest);
                    stack.push(first);
                }
                SExp::Atom => {
                    let len = allocator.atom_len(node) as u64;
                    cost = cost.saturating_add(TREE_ATOM_BYTE_COST.saturating_mul(len));
                }
            }

            if cost > remaining {
                return Err(self.exceeded());
            }
        }

        self.remaining = Some(remaining - cost);

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use clvm_traits::{ToClvm, clvm_quote};

    use super::*;

    /// Builds a value where each level is a pair of the level below it with itself, so the tree it stands for has
    /// `2^levels` leaves while the allocator only holds `levels` pairs.
    fn shared_tree(allocator: &mut Allocator, levels: usize) -> NodePtr {
        let mut node = NodePtr::NIL;

        for _ in 0..levels {
            node = allocator.new_pair(node, node).unwrap();
        }

        node
    }

    #[test]
    fn test_charge_tree() -> anyhow::Result<()> {
        let mut allocator = Allocator::new();
        let value = (1, ("hello", ())).to_clvm(&mut allocator)?;

        // Two pairs, and the atoms 1, "hello" and nil.
        let expected = 5 * STEP_COST + (1 + 5) * TREE_ATOM_BYTE_COST;

        let mut budget = CostBudget::new(expected);
        budget.charge_tree(&allocator, value)?;
        assert_eq!(budget.remaining(), Some(0));

        let mut budget = CostBudget::new(expected - 1);
        assert!(matches!(
            budget.charge_tree(&allocator, value),
            Err(DriverError::CostBudgetExceeded)
        ));
        assert_eq!(budget.remaining(), Some(0));

        Ok(())
    }

    #[test]
    fn test_charge_shared_tree() {
        let mut allocator = Allocator::new();

        // The tree has 2^64 leaves, so walking it would never finish, but the budget runs out first.
        let value = shared_tree(&mut allocator, 64);
        let mut budget = CostBudget::new(1_000_000);
        assert!(matches!(
            budget.charge_tree(&allocator, value),
            Err(DriverError::CostBudgetExceeded)
        ));

        // A tree with 2^10 leaves has 2^11 - 1 nodes, each of which is charged.
        let value = shared_tree(&mut allocator, 10);
        let mut budget = CostBudget::new(u64::MAX);
        budget.charge_tree(&allocator, value).unwrap();
        assert_eq!(
            budget.remaining(),
            Some(u64::MAX - ((1 << 11) - 1) * STEP_COST)
        );
    }

    #[test]
    fn test_unmetered() -> anyhow::Result<()> {
        let mut allocator = Allocator::new();
        let value = shared_tree(&mut allocator, 64);

        let mut budget = CostBudget::unmetered();
        budget.charge(u64::MAX)?;
        budget.charge_tree(&allocator, value)?;
        assert_eq!(budget.remaining(), None);

        Ok(())
    }

    #[test]
    fn test_run() -> anyhow::Result<()> {
        let mut allocator = Allocator::new();
        let puzzle = clvm_quote!(42).to_clvm(&mut allocator)?;

        let mut budget = CostBudget::new(1_000_000);
        let output = budget.run(&mut allocator, puzzle, NodePtr::NIL)?;
        assert_eq!(allocator.small_number(output), Some(42));

        // The quote costs 20, and the output is a single atom.
        let spent = 1_000_000 - budget.remaining().unwrap();
        assert_eq!(spent, 20 + STEP_COST + TREE_ATOM_BYTE_COST);

        // A budget that's too small fails with the budget error, and is used up.
        let mut budget = CostBudget::new(10);
        assert!(matches!(
            budget.run(&mut allocator, puzzle, NodePtr::NIL),
            Err(DriverError::CostBudgetExceeded)
        ));
        assert_eq!(budget.remaining(), Some(0));

        // An empty budget doesn't run the puzzle without a limit.
        assert!(matches!(
            budget.run(&mut allocator, puzzle, NodePtr::NIL),
            Err(DriverError::CostBudgetExceeded)
        ));

        Ok(())
    }

    #[test]
    fn test_run_failure_uses_up_budget() -> anyhow::Result<()> {
        let mut allocator = Allocator::new();

        // (x) raises an error.
        let puzzle = clvmr::serde::node_from_bytes(&mut allocator, &[0xff, 0x08, 0x80])?;

        let mut budget = CostBudget::new(1_000_000);
        assert!(matches!(
            budget.run(&mut allocator, puzzle, NodePtr::NIL),
            Err(DriverError::Eval(_))
        ));
        assert_eq!(budget.remaining(), Some(0));

        // Later runs and walks say that the budget was used up by a failing puzzle.
        let quoted = clvm_quote!(42).to_clvm(&mut allocator)?;
        assert!(matches!(
            budget.run(&mut allocator, quoted, NodePtr::NIL),
            Err(DriverError::FailedPuzzleUsedUpCostBudget)
        ));
        assert!(matches!(
            budget.charge_tree(&allocator, quoted),
            Err(DriverError::FailedPuzzleUsedUpCostBudget)
        ));

        Ok(())
    }
}
