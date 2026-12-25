use chia_protocol::Bytes32;
use chia_puzzle_types::{EveProof, LineageProof, Proof, singleton::SingletonSolution};
use clvm_traits::FromClvm;
use clvmr::{Allocator, NodePtr, SExp};
use num_bigint::BigInt;

use crate::{ActionLayer, DriverError, Layer, Puzzle, SingletonLayer};

/// Decodes an integer that a puzzle only used in calculations.
///
/// Such an integer can have any number of redundant leading bytes, but [`FromClvm`] fails if there
/// are too many of them.
pub(crate) fn decode_integer<T>(allocator: &Allocator, ptr: NodePtr) -> Result<T, DriverError>
where
    T: TryFrom<BigInt>,
{
    let SExp::Atom = allocator.sexp(ptr) else {
        return Err(clvm_traits::FromClvmError::ExpectedAtom.into());
    };

    allocator
        .number(ptr)
        .try_into()
        .map_err(|_| DriverError::ArithmeticOverflow)
}

/// Returns the action Merkle root of the action layer singleton with the launcher id, or [`None`] if
/// the puzzle isn't one.
///
/// This doesn't decode anything else, such as the state or finalizer. So it can be used on the
/// puzzles of other singletons, which can have an action layer with a different state.
pub(crate) fn action_layer_merkle_root(
    allocator: &Allocator,
    puzzle: Puzzle,
    launcher_id: Bytes32,
) -> Option<Bytes32> {
    let singleton = SingletonLayer::<Puzzle>::parse_puzzle(allocator, puzzle).ok()??;
    if singleton.launcher_id != launcher_id {
        return None;
    }

    let (merkle_root, _) =
        ActionLayer::<NodePtr>::extract_merkle_root_and_state(allocator, singleton.inner_puzzle)
            .ok()??;
    Some(merkle_root)
}

/// Parses the solution of a singleton spend the way that the singleton puzzle does, which ignores
/// anything after the values that it uses.
pub(crate) fn parse_singleton_solution(
    allocator: &Allocator,
    solution: NodePtr,
) -> Result<SingletonSolution<NodePtr>, DriverError> {
    let (lineage_proof, (amount, (inner_solution, _))) =
        <((_, (NodePtr, NodePtr)), (u64, (NodePtr, NodePtr)))>::from_clvm(allocator, solution)?;
    let (parent_parent_coin_info, (second, rest)) = lineage_proof;

    let lineage_proof = if let SExp::Pair(parent_amount, _) = allocator.sexp(rest) {
        Proof::Lineage(LineageProof {
            parent_parent_coin_info,
            parent_inner_puzzle_hash: FromClvm::from_clvm(allocator, second)?,
            parent_amount: FromClvm::from_clvm(allocator, parent_amount)?,
        })
    } else {
        Proof::Eve(EveProof {
            parent_parent_coin_info,
            parent_amount: FromClvm::from_clvm(allocator, second)?,
        })
    };

    Ok(SingletonSolution {
        lineage_proof,
        amount,
        inner_solution,
    })
}

#[cfg(test)]
mod tests {
    use clvm_traits::ToClvm;
    use rstest::rstest;

    use super::*;

    #[rstest]
    #[case(0, &[], 0)]
    #[case(0, &[5], 5)]
    #[case(0, &[0x85], 0x85)]
    #[case(0, &[0xff; 8], i128::from(u64::MAX))]
    #[case(0xff, &[0x85], -123)]
    #[case(0xff, &[0x05], -251)]
    fn test_decode_padded_integer(
        #[case] padding: u8,
        #[case] value: &[u8],
        #[case] expected: i128,
        #[values(1, 24, 64, 65, 1000)] count: usize,
    ) -> anyhow::Result<()> {
        let mut allocator = Allocator::new();

        let ptr = allocator.new_atom(&[&vec![padding; count], value].concat())?;
        assert_eq!(decode_integer::<i128>(&allocator, ptr)?, expected);
        assert_eq!(
            decode_integer::<u64>(&allocator, ptr).ok(),
            u64::try_from(expected).ok()
        );

        Ok(())
    }

    #[test]
    fn test_decode_invalid_integer() -> anyhow::Result<()> {
        let mut allocator = Allocator::new();

        let pair = (1, 2).to_clvm(&mut allocator)?;
        assert!(decode_integer::<u64>(&allocator, pair).is_err());

        let too_large = u128::MAX.to_clvm(&mut allocator)?;
        assert!(decode_integer::<u64>(&allocator, too_large).is_err());

        Ok(())
    }

    #[test]
    fn test_parse_singleton_solution_ignores_extra_values() -> anyhow::Result<()> {
        let mut allocator = Allocator::new();
        let lineage = LineageProof {
            parent_parent_coin_info: Bytes32::new([1; 32]),
            parent_inner_puzzle_hash: Bytes32::new([2; 32]),
            parent_amount: 3,
        };
        let eve = EveProof {
            parent_parent_coin_info: Bytes32::new([1; 32]),
            parent_amount: 3,
        };

        let odd_lineage = (
            lineage.parent_parent_coin_info,
            (lineage.parent_inner_puzzle_hash, (3, 4)),
        )
            .to_clvm(&mut allocator)?;
        let lineage_ptr = lineage.to_clvm(&mut allocator)?;
        let eve_ptr = eve.to_clvm(&mut allocator)?;

        for (ptr, expected) in [
            (lineage_ptr, Proof::Lineage(lineage)),
            (odd_lineage, Proof::Lineage(lineage)),
            (eve_ptr, Proof::Eve(eve)),
        ] {
            for terminator in [0, 7] {
                let solution = (ptr, (1, ("inner", terminator))).to_clvm(&mut allocator)?;
                let parsed = parse_singleton_solution(&allocator, solution)?;
                assert_eq!(parsed.lineage_proof, expected);
                assert_eq!(parsed.amount, 1);
                assert_eq!(
                    String::from_clvm(&allocator, parsed.inner_solution)?,
                    "inner"
                );
            }
        }

        Ok(())
    }
}
