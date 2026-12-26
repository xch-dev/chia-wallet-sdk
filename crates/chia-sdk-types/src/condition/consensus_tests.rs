//! Compares how conditions are parsed with how consensus parses them, for every condition consensus knows, written
//! in both the usual way and in every unusual way that could make the two disagree.
//!
//! Consensus is stricter by default (in the mempool) than it has to be (in a block). The mempool rejects unknown
//! conditions, extra arguments and arguments that don't end in nil, but they're valid in a block. So these tests compare
//! with the rules for blocks, and check that the mempool never reads a condition differently.

use chia_bls::PublicKey;
use chia_consensus::{
    conditions::{Condition as ConsensusCondition, parse_args},
    flags::{ConsensusFlags, MEMPOOL_MODE},
    messages::SpendId,
    opcodes::parse_opcode,
};
use chia_protocol::Bytes;
use chia_puzzle_types::Memos;
use clvm_traits::{FromClvm, ToClvm};
use clvmr::{Allocator, NodePtr, SExp, serde::node_to_bytes};

use super::{Condition, conditions::AggSig};

/// What a condition means, with any CLVM values serialized.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Meaning {
    /// The opcode isn't a condition that consensus knows, so it has no effect.
    Unknown,
    /// Consensus rejects the whole spend.
    Rejected,
    /// The condition is valid, but always true.
    AlwaysTrue,
    /// The condition with the opcode is enforced, with these arguments.
    Enforced(u16, Vec<Vec<u8>>),
}

fn bytes(allocator: &Allocator, ptr: NodePtr) -> Vec<u8> {
    node_to_bytes(allocator, ptr).unwrap()
}

fn encode(value: impl ToClvm<Allocator>) -> Vec<u8> {
    let mut allocator = Allocator::new();
    let ptr = value.to_clvm(&mut allocator).unwrap();
    bytes(&allocator, ptr)
}

/// The arguments that consensus reads for one side of a message.
fn spend_id(allocator: &Allocator, id: &SpendId) -> Vec<Vec<u8>> {
    let atom = |ptr: &NodePtr| bytes(allocator, *ptr);

    match id {
        SpendId::OwnedCoinId(..) | SpendId::None => vec![],
        SpendId::CoinId(id) => vec![atom(id)],
        SpendId::Parent(parent) => vec![atom(parent)],
        SpendId::Puzzle(puzzle) => vec![atom(puzzle)],
        SpendId::Amount(amount) => vec![encode(*amount)],
        SpendId::PuzzleAmount(puzzle, amount) => vec![atom(puzzle), encode(*amount)],
        SpendId::ParentAmount(parent, amount) => vec![atom(parent), encode(*amount)],
        SpendId::ParentPuzzle(parent, puzzle) => vec![atom(parent), atom(puzzle)],
    }
}

fn consensus_meaning(allocator: &Allocator, condition: NodePtr, flags: ConsensusFlags) -> Meaning {
    // An atom in the list of conditions fails the spend.
    let SExp::Pair(opcode, args) = allocator.sexp(condition) else {
        return Meaning::Rejected;
    };

    let Some(opcode) = parse_opcode(allocator, opcode, flags) else {
        return if flags.contains(ConsensusFlags::NO_UNKNOWN_CONDS) {
            Meaning::Rejected
        } else {
            Meaning::Unknown
        };
    };

    let Ok(condition) = parse_args(allocator, args, opcode, flags) else {
        return Meaning::Rejected;
    };

    let atom = |ptr: NodePtr| bytes(allocator, ptr);

    let args = match condition {
        ConsensusCondition::Skip | ConsensusCondition::SkipRelativeCondition => {
            return Meaning::AlwaysTrue;
        }
        // Unknown conditions with a two byte opcode only have a cost.
        ConsensusCondition::Softfork(_) if opcode != 90 => return Meaning::Unknown,
        ConsensusCondition::Softfork(cost) => vec![encode(cost / 10_000)],
        ConsensusCondition::AggSigUnsafe(public_key, message)
        | ConsensusCondition::AggSigMe(public_key, message)
        | ConsensusCondition::AggSigParent(public_key, message)
        | ConsensusCondition::AggSigPuzzle(public_key, message)
        | ConsensusCondition::AggSigAmount(public_key, message)
        | ConsensusCondition::AggSigPuzzleAmount(public_key, message)
        | ConsensusCondition::AggSigParentAmount(public_key, message)
        | ConsensusCondition::AggSigParentPuzzle(public_key, message) => {
            // Whether the public key is valid is checked when the condition is added to the spend.
            let Ok(key) = PublicKey::from_clvm(allocator, public_key) else {
                return Meaning::Rejected;
            };
            if key.is_inf() {
                return Meaning::Rejected;
            }
            vec![atom(public_key), atom(message)]
        }
        ConsensusCondition::CreateCoin(puzzle_hash, amount, hint) => {
            vec![atom(puzzle_hash), encode(amount), atom(hint)]
        }
        ConsensusCondition::ReserveFee(value)
        | ConsensusCondition::AssertMyAmount(value)
        | ConsensusCondition::AssertMyBirthSeconds(value)
        | ConsensusCondition::AssertSecondsRelative(value)
        | ConsensusCondition::AssertSecondsAbsolute(value)
        | ConsensusCondition::AssertBeforeSecondsRelative(value)
        | ConsensusCondition::AssertBeforeSecondsAbsolute(value) => vec![encode(value)],
        ConsensusCondition::AssertMyBirthHeight(value)
        | ConsensusCondition::AssertHeightRelative(value)
        | ConsensusCondition::AssertHeightAbsolute(value)
        | ConsensusCondition::AssertBeforeHeightRelative(value)
        | ConsensusCondition::AssertBeforeHeightAbsolute(value) => vec![encode(value)],
        ConsensusCondition::CreateCoinAnnouncement(value)
        | ConsensusCondition::CreatePuzzleAnnouncement(value)
        | ConsensusCondition::AssertCoinAnnouncement(value)
        | ConsensusCondition::AssertPuzzleAnnouncement(value)
        | ConsensusCondition::AssertConcurrentSpend(value)
        | ConsensusCondition::AssertConcurrentPuzzle(value)
        | ConsensusCondition::AssertMyCoinId(value)
        | ConsensusCondition::AssertMyParentId(value)
        | ConsensusCondition::AssertMyPuzzlehash(value) => vec![atom(value)],
        ConsensusCondition::AssertEphemeral => vec![],
        // One side of the mode is returned separately, and the other decides which arguments are read.
        ConsensusCondition::SendMessage(_, id, message)
        | ConsensusCondition::ReceiveMessage(id, _, message) => {
            let SExp::Pair(mode, _) = allocator.sexp(args) else {
                unreachable!("the mode was read")
            };
            [vec![atom(mode), atom(message)], spend_id(allocator, &id)].concat()
        }
    };

    Meaning::Enforced(opcode, args)
}

/// How many arguments consensus reads for a side of a message with the given 3 bits.
fn message_args(bits: u8) -> usize {
    if bits == 0b111 {
        1
    } else {
        bits.count_ones() as usize
    }
}

fn sdk_meaning(allocator: &Allocator, condition: NodePtr) -> Meaning {
    let atom = |ptr: NodePtr| bytes(allocator, ptr);

    let condition = Condition::<NodePtr>::from_clvm(allocator, condition).unwrap();

    if let Some(AggSig {
        kind,
        public_key,
        message,
    }) = condition.clone().into_agg_sig()
    {
        return Meaning::Enforced(kind as u16, vec![encode(public_key), encode(message)]);
    }

    let (opcode, args) = match condition {
        Condition::Remark(_) => return Meaning::AlwaysTrue,
        Condition::CreateCoin(condition) => {
            // Consensus only uses the first memo, if it's an atom that's short enough to be a hint.
            let hint = match condition.memos {
                Memos::Some(memos) => match allocator.sexp(memos) {
                    SExp::Pair(first, _)
                        if matches!(allocator.sexp(first), SExp::Atom)
                            && allocator.atom_len(first) <= 32 =>
                    {
                        atom(first)
                    }
                    _ => encode(()),
                },
                Memos::None => encode(()),
            };
            (
                51,
                vec![
                    encode(condition.puzzle_hash),
                    encode(condition.amount),
                    hint,
                ],
            )
        }
        Condition::ReserveFee(condition) => (52, vec![encode(condition.amount)]),
        Condition::CreateCoinAnnouncement(condition) => (60, vec![encode(condition.message)]),
        Condition::AssertCoinAnnouncement(condition) => {
            (61, vec![encode(condition.announcement_id)])
        }
        Condition::CreatePuzzleAnnouncement(condition) => (62, vec![encode(condition.message)]),
        Condition::AssertPuzzleAnnouncement(condition) => {
            (63, vec![encode(condition.announcement_id)])
        }
        Condition::AssertConcurrentSpend(condition) => (64, vec![encode(condition.coin_id)]),
        Condition::AssertConcurrentPuzzle(condition) => (65, vec![encode(condition.puzzle_hash)]),
        Condition::SendMessage(condition) => {
            let count = message_args(condition.mode & 0b111);
            let mut args = vec![encode(condition.mode), encode(condition.message)];
            args.extend(condition.data.into_iter().take(count).map(atom));
            (66, args)
        }
        Condition::ReceiveMessage(condition) => {
            let count = message_args((condition.mode >> 3) & 0b111);
            let mut args = vec![encode(condition.mode), encode(condition.message)];
            args.extend(condition.data.into_iter().take(count).map(atom));
            (67, args)
        }
        Condition::AssertMyCoinId(condition) => (70, vec![encode(condition.coin_id)]),
        Condition::AssertMyParentId(condition) => (71, vec![encode(condition.parent_id)]),
        Condition::AssertMyPuzzleHash(condition) => (72, vec![encode(condition.puzzle_hash)]),
        Condition::AssertMyAmount(condition) => (73, vec![encode(condition.amount)]),
        Condition::AssertMyBirthSeconds(condition) => (74, vec![encode(condition.seconds)]),
        Condition::AssertMyBirthHeight(condition) => (75, vec![encode(condition.height)]),
        Condition::AssertEphemeral(_) => (76, vec![]),
        Condition::AssertSecondsRelative(condition) => (80, vec![encode(condition.seconds)]),
        Condition::AssertSecondsAbsolute(condition) => (81, vec![encode(condition.seconds)]),
        Condition::AssertHeightRelative(condition) => (82, vec![encode(condition.height)]),
        Condition::AssertHeightAbsolute(condition) => (83, vec![encode(condition.height)]),
        Condition::AssertBeforeSecondsRelative(condition) => (84, vec![encode(condition.seconds)]),
        Condition::AssertBeforeSecondsAbsolute(condition) => (85, vec![encode(condition.seconds)]),
        Condition::AssertBeforeHeightRelative(condition) => (86, vec![encode(condition.height)]),
        Condition::AssertBeforeHeightAbsolute(condition) => (87, vec![encode(condition.height)]),
        Condition::Softfork(condition) => (90, vec![encode(condition.cost)]),
        // Puzzles handle the rest before consensus sees them.
        _ => return Meaning::Unknown,
    };

    Meaning::Enforced(opcode, args)
}

fn atom(value: &[u8]) -> Vec<u8> {
    value.to_vec()
}

/// Arguments of every size and encoding that could be read differently.
fn unusual_atoms() -> Vec<Vec<u8>> {
    let mut atoms = vec![
        atom(&[]),
        atom(&[0]),
        atom(&[1]),
        atom(&[0, 1]),
        atom(&[0, 0, 1]),
        atom(&[0x7f]),
        atom(&[0x80]),
        atom(&[0, 0x80]),
        atom(&[0, 0, 0x80]),
        atom(&[0x8f]),
        atom(&[0xff]),
        atom(&[0xff, 0x8f]),
        atom(&[0xff, 0xff]),
        PublicKey::default().to_bytes().to_vec(),
        PublicKey::generator().to_bytes().to_vec(),
    ];

    // The largest and smallest values of each size, with and without the padding that they need.
    for length in [4, 5, 8, 9] {
        for first in [0x00, 0x01, 0x7f, 0x80, 0xff] {
            for rest in [0x00, 0xff] {
                let mut value = vec![rest; length];
                value[0] = first;
                atoms.push(value);
            }
        }
    }

    for length in [20, 31, 32, 33, 47, 48, 49, 64, 65, 1023, 1024, 1025] {
        atoms.push(vec![1; length]);
        atoms.push([vec![0], vec![1; length]].concat());
    }

    atoms
}

/// The usual arguments of a condition that consensus knows.
fn usual_args(opcode: u8) -> Vec<Vec<u8>> {
    match opcode {
        43..=50 => vec![
            PublicKey::generator().to_bytes().to_vec(),
            b"message".to_vec(),
        ],
        51 => vec![vec![1; 32], atom(&[5])],
        60 | 62 => vec![b"message".to_vec()],
        61 | 63..=65 | 70..=72 => vec![vec![1; 32]],
        66 | 67 => vec![atom(&[0b01_0010]), b"message".to_vec(), vec![1; 32]],
        52 | 73..=75 | 80..=87 | 90 => vec![atom(&[5])],
        _ => vec![],
    }
}

/// How a list of arguments ends.
fn endings(allocator: &mut Allocator) -> Vec<NodePtr> {
    let one = allocator.one();
    let bytes32 = allocator.new_atom(&[1; 32]).unwrap();
    let memo = allocator.new_pair(bytes32, NodePtr::NIL).unwrap();

    // Nothing, an atom that isn't nil, and extra arguments that end in either. The first extra argument of
    // CREATE_COIN is its memos, which can be anything.
    let mut endings = vec![NodePtr::NIL, one, bytes32];
    for first in [NodePtr::NIL, one, bytes32, memo] {
        for rest in [NodePtr::NIL, one, memo] {
            endings.push(allocator.new_pair(first, rest).unwrap());
        }
    }
    endings
}

fn known_opcodes() -> Vec<u8> {
    let mut allocator = Allocator::new();

    (0..=u8::MAX)
        .filter(|&opcode| {
            let ptr = allocator.new_atom(&[opcode]).unwrap();
            parse_opcode(&allocator, ptr, ConsensusFlags::empty()).is_some()
        })
        .collect()
}

/// Checks the condition, and returns a description of it if it's parsed differently than consensus would.
fn compare(
    allocator: &mut Allocator,
    opcode: &[u8],
    args: &[Vec<u8>],
    ending: NodePtr,
) -> Option<String> {
    let mut condition = ending;
    for arg in args.iter().rev() {
        let arg = allocator.new_atom(arg).unwrap();
        condition = allocator.new_pair(arg, condition).unwrap();
    }
    let opcode = allocator.new_atom(opcode).unwrap();
    let condition = allocator.new_pair(opcode, condition).unwrap();

    let block = consensus_meaning(allocator, condition, ConsensusFlags::empty());
    let mempool = consensus_meaning(allocator, condition, MEMPOOL_MODE);
    let sdk = sdk_meaning(allocator, condition);

    // The mempool rejects more, but doesn't read anything differently.
    assert!(
        mempool == block || mempool == Meaning::Rejected,
        "{mempool:?} in the mempool, {block:?} in a block"
    );

    let agrees = match block {
        // The spend can't be confirmed, so it doesn't matter how the condition is parsed.
        Meaning::Rejected => true,
        // A timelock that's always true can't be represented, so it's kept as `Condition::Other`.
        Meaning::AlwaysTrue => matches!(sdk, Meaning::AlwaysTrue | Meaning::Unknown),
        Meaning::Unknown | Meaning::Enforced(..) => sdk == block,
    };

    (!agrees).then(|| {
        format!(
            "{}: {sdk:?}, but consensus {block:?} (mempool {mempool:?})",
            hex::encode(bytes(allocator, condition))
        )
    })
}

fn assert_no_differences(differences: &[String]) {
    assert!(
        differences.is_empty(),
        "{} conditions are parsed differently than consensus:\n{}",
        differences.len(),
        differences
            .iter()
            .take(40)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n")
    );
}

#[test]
fn test_known_opcodes() {
    assert_eq!(
        known_opcodes(),
        [
            vec![1],
            (43..=52).collect(),
            (60..=67).collect(),
            (70..=76).collect(),
            (80..=87).collect(),
            vec![90]
        ]
        .concat()
    );
}

/// Every one byte opcode, on its own and with a byte before or after it, with the arguments of the condition it could be mistaken for.
#[test]
fn test_opcodes_match_consensus() {
    let mut differences = Vec::new();

    for first in 0..=u8::MAX {
        let mut allocator = Allocator::new();
        let endings = endings(&mut allocator);

        for opcode in [
            vec![first],
            vec![0, first],
            vec![0, 0, first],
            vec![0xff, first],
            vec![first, 0],
            vec![1, first],
        ] {
            for args in known_opcodes().into_iter().map(usual_args) {
                for &ending in &endings {
                    differences.extend(compare(&mut allocator, &opcode, &args, ending));
                }
            }
        }
    }

    assert_no_differences(&differences);
}

/// Every condition, with each argument replaced or left out, and every way the list can end.
#[test]
fn test_args_match_consensus() {
    let mut differences = Vec::new();

    for opcode in known_opcodes() {
        let mut allocator = Allocator::new();
        let endings = endings(&mut allocator);
        let usual = usual_args(opcode);

        for count in 0..=usual.len() {
            for &ending in &endings {
                differences.extend(compare(&mut allocator, &[opcode], &usual[..count], ending));
            }
        }

        for index in 0..usual.len() {
            for value in unusual_atoms() {
                let mut args = usual.clone();
                args[index] = value;

                for &ending in &endings {
                    differences.extend(compare(&mut allocator, &[opcode], &args, ending));
                }
            }
        }
    }

    assert_no_differences(&differences);
}

/// Messages with every mode, and the arguments that it asks for (or too few or many).
#[test]
fn test_messages_match_consensus() {
    let mut differences = Vec::new();

    let args = [vec![1; 32], atom(&[5]), vec![2; 32], atom(&[0, 5])];

    for opcode in [66, 67] {
        for mode in 0..=u8::MAX {
            let mut allocator = Allocator::new();
            let endings = endings(&mut allocator);

            for first in 0..args.len() {
                for count in 0..=args.len() - first {
                    for mode in [vec![mode], vec![0, mode]] {
                        let args =
                            [&[mode, b"message".to_vec()], &args[first..first + count]].concat();
                        for &ending in &endings {
                            differences.extend(compare(&mut allocator, &[opcode], &args, ending));
                        }
                    }
                }
            }
        }
    }

    assert_no_differences(&differences);
}

/// [`AggSig`] can also be parsed directly, without [`Condition`].
#[test]
fn test_agg_sig_opcodes_match_consensus() {
    for opcode in known_opcodes() {
        for (padding, is_known) in [(vec![], true), (vec![0], false), (vec![0, 0], false)] {
            let mut allocator = Allocator::new();
            let opcode_ptr = allocator
                .new_atom(&[padding, vec![opcode]].concat())
                .unwrap();
            let condition = (
                opcode_ptr,
                (
                    PublicKey::generator(),
                    (Bytes::from(b"message".to_vec()), ()),
                ),
            )
                .to_clvm(&mut allocator)
                .unwrap();

            assert_eq!(
                AggSig::from_clvm(&allocator, condition).is_ok(),
                is_known && (43..=50).contains(&opcode),
                "opcode {opcode}"
            );
        }
    }
}
