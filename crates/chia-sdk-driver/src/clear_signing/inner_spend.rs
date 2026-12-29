use chia_protocol::Bytes32;
use chia_sdk_types::{
    Condition, MerkleTree,
    puzzles::{
        DelegatedPuzzleFeederSolution, OneOfNSolution, P2OneOfManySolution, SingletonMemberSolution,
    },
    tree_hash_ptr,
};
use clvm_traits::{FromClvm, match_quote};
use clvmr::{Allocator, NodePtr};

use crate::{
    AugmentedConditionLayer, ClawbackV2, CostBudget, DelegatedPuzzleFeederLayer, DriverError,
    IndexWrapperLayer, Layer, P2ConditionsOrSingletonVersion, P2OneOfManyLayer, Puzzle,
    RevealedP2Puzzle, Reveals, SingletonMemberLayer, Spend,
    clear_signing::delegated_spend::parse_delegated_spend_with_budget,
};

/// The custody of a coin's p2 puzzle, as parsed by [`parse_inner_spend`].
#[derive(Debug, Clone)]
pub struct InnerSpend {
    /// The clawback the coin is locked in, and the path it's spent with, if the clawback was revealed.
    pub clawback: Option<ClawbackInfo>,
    /// The p2 puzzle that controls the coin and the conditions it outputs, or `None` if it isn't recognized.
    pub custody: Option<CustodyInfo>,
}

/// A revealed clawback that a coin is locked in, and the path it's spent with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClawbackInfo {
    /// The clawback.
    pub clawback: ClawbackV2,
    /// The path of the clawback's merkle tree that the spend uses, as identified by its merkle proof.
    pub path: ClawbackPath,
}

impl ClawbackInfo {
    /// Creates the clawback info.
    pub fn new(clawback: ClawbackV2, path: ClawbackPath) -> Self {
        Self { clawback, path }
    }
}

/// The path that a clawback is spent with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClawbackPath {
    /// The sender claws the coin back, which is only possible before the clawback expires.
    Sender,
    /// The receiver claims the coin, which is only possible after the clawback expires.
    Receiver,
    /// Anyone sends the coin to the receiver after the clawback expires. The inner conditions aren't parsed.
    PushThrough,
}

/// The p2 puzzle that controls a coin, and the conditions it outputs when spent.
#[derive(Debug, Clone)]
pub enum CustodyInfo {
    /// A [`P2Singleton`](crate::P2Singleton) of a vault, spent with a delegated puzzle of quoted conditions. The
    /// vault must send the coin a message with the delegated puzzle's hash.
    P2Singleton(P2SingletonInfo),
    /// A p2 puzzle that is itself a quoted list of conditions, so anyone can spend it, but only to output them.
    DelegatedConditions(Vec<Condition>),
    /// A revealed [`P2ConditionsOrSingleton`](crate::P2ConditionsOrSingleton), spent with the singleton path and a
    /// delegated puzzle of quoted conditions. The vault must send the coin a message with the delegated puzzle's
    /// hash, but the spend is only bound to it if
    /// [`is_message_bound`](P2ConditionsOrSingletonInfo::is_message_bound).
    P2ConditionsOrSingleton(P2ConditionsOrSingletonInfo),
}

impl CustodyInfo {
    /// The conditions that the p2 puzzle outputs.
    pub fn conditions(&self) -> &[Condition] {
        match self {
            Self::P2Singleton(P2SingletonInfo { conditions, .. })
            | Self::P2ConditionsOrSingleton(P2ConditionsOrSingletonInfo { conditions, .. })
            | Self::DelegatedConditions(conditions) => conditions,
        }
    }

    /// Whether the spend must receive a message from the vault, which commits to its conditions.
    pub fn receives_message(&self) -> bool {
        matches!(
            self,
            Self::P2Singleton(_) | Self::P2ConditionsOrSingleton(_)
        )
    }

    /// Whether the vault's message can only be received by this p2 puzzle's spend path, so that the conditions it
    /// commits to are guaranteed to be output if the transaction is valid. This is false for a spend that doesn't
    /// receive a message, and for a [`P2ConditionsOrSingleton`](Self::P2ConditionsOrSingleton) spend that isn't
    /// [`is_message_bound`](P2ConditionsOrSingletonInfo::is_message_bound).
    ///
    /// This only covers the p2 puzzle. If the coin is locked in a clawback, another path of the clawback could still
    /// receive the message, which [`parse_vault_transaction`](crate::parse_vault_transaction) checks separately.
    pub fn is_message_bound(&self) -> bool {
        match self {
            Self::P2Singleton(_) => true,
            Self::P2ConditionsOrSingleton(info) => info.is_message_bound(),
            Self::DelegatedConditions(_) => false,
        }
    }

    /// Whether the spend receives a vault message without being bound to it, so that its conditions and children
    /// aren't guaranteed. See [`P2ConditionsOrSingletonInfo::is_message_bound`].
    pub fn is_unbound(&self) -> bool {
        self.receives_message() && !self.is_message_bound()
    }
}

/// A spend of a [`P2Singleton`](crate::P2Singleton) coin.
#[derive(Debug, Clone)]
pub struct P2SingletonInfo {
    /// The launcher id of the vault that controls the coin.
    pub launcher_id: Bytes32,
    /// The nonce of the p2 puzzle, which gives each vault more than one address.
    pub nonce: usize,
    /// The conditions of the delegated puzzle.
    pub conditions: Vec<Condition>,
    /// The puzzle hash of the p2 puzzle.
    pub p2_puzzle_hash: Bytes32,
}

/// A spend of a [`P2ConditionsOrSingleton`](crate::P2ConditionsOrSingleton) coin with the singleton path.
#[derive(Debug, Clone)]
pub struct P2ConditionsOrSingletonInfo {
    /// The launcher id of the vault that controls the coin.
    pub launcher_id: Bytes32,
    /// The nonce of the p2 puzzle.
    pub nonce: usize,
    /// The conditions of the delegated puzzle. These must include `ASSERT_MY_COIN_ID` for the spend to be verified.
    pub conditions: Vec<Condition>,
    /// The puzzle hash of the p2 puzzle.
    pub p2_puzzle_hash: Bytes32,
    /// The version of the fixed path, if it was revealed with
    /// [`Reveals::reveal_p2_conditions_or_singleton_fixed_path`].
    pub fixed_path_version: Option<P2ConditionsOrSingletonVersion>,
}

impl P2ConditionsOrSingletonInfo {
    /// Whether the vault's message can only be received by this spend path, which is the case if the fixed path was
    /// revealed as the [`FixedPuzzleMember`](P2ConditionsOrSingletonVersion::FixedPuzzleMember) version, with the
    /// conditions it quotes. That fixed path can only output those conditions, which can't receive the message, since
    /// the message commits to the coin id (with `ASSERT_MY_COIN_ID`) and therefore to the fixed path.
    ///
    /// Otherwise, the fixed path could receive the message while outputting other conditions. A
    /// [`Legacy`](P2ConditionsOrSingletonVersion::Legacy) fixed path runs a delegated puzzle that anyone can choose, and
    /// a fixed path that wasn't revealed could be any puzzle. Then the conditions of this spend aren't guaranteed, so
    /// nothing they assert, reserve, or create can be relied on.
    pub fn is_message_bound(&self) -> bool {
        self.fixed_path_version == Some(P2ConditionsOrSingletonVersion::FixedPuzzleMember)
    }
}

type P2SingletonLayers = IndexWrapperLayer<usize, DelegatedPuzzleFeederLayer<SingletonMemberLayer>>;

/// Parses the p2 puzzle and solution of a coin into its [`InnerSpend`].
///
/// [`P2Singleton`](crate::P2Singleton) puzzles are recognized directly. Clawbacks and
/// [`P2ConditionsOrSingleton`](crate::P2ConditionsOrSingleton) puzzles (and partial offers, with the `chip-0052`
/// feature) are only recognized if they've been revealed in the [`Reveals`], and the custody inside a clawback is
/// parsed as well (returning [`DriverError::NestedClawback`] for a clawback inside another). So is the custody of a
/// partial offer's maker path, if it receives a message from the vault, while its fill path has no custody. Any other
/// puzzle that is a quoted list of conditions is [`CustodyInfo::DelegatedConditions`] (or
/// [`DriverError::InvalidDelegatedSpendFormat`] if its conditions can't be clear signed), and anything else has no
/// custody.
pub fn parse_inner_spend(
    reveals: &Reveals,
    allocator: &Allocator,
    puzzle: Puzzle,
    solution: NodePtr,
) -> Result<InnerSpend, DriverError> {
    parse_inner_spend_with_budget(
        reveals,
        allocator,
        puzzle,
        solution,
        &mut CostBudget::for_runs(1),
    )
}

/// Like [`parse_inner_spend`], but charges the budget for parsing the conditions first.
pub(crate) fn parse_inner_spend_with_budget(
    reveals: &Reveals,
    allocator: &Allocator,
    puzzle: Puzzle,
    solution: NodePtr,
    budget: &mut CostBudget,
) -> Result<InnerSpend, DriverError> {
    let p2_puzzle_hash = puzzle.curried_puzzle_hash().into();

    if let Some(puzzle) = P2SingletonLayers::parse_puzzle(allocator, puzzle)? {
        let solution = P2SingletonLayers::parse_solution(allocator, solution)?;
        let delegated_spend = Spend::new(solution.delegated_puzzle, solution.delegated_solution);
        let conditions = parse_delegated_spend_with_budget(allocator, delegated_spend, budget)?;

        Ok(InnerSpend {
            clawback: None,
            custody: Some(CustodyInfo::P2Singleton(P2SingletonInfo {
                launcher_id: puzzle.inner_puzzle.inner_puzzle.launcher_id,
                nonce: puzzle.nonce,
                conditions,
                p2_puzzle_hash,
            })),
        })
    } else if let Some(p2_puzzle) = reveals.p2_puzzle(puzzle.curried_puzzle_hash()) {
        match p2_puzzle {
            RevealedP2Puzzle::Clawback(clawback) => {
                let solution = P2OneOfManyLayer::parse_solution(allocator, solution)?;
                let path = clawback_path(allocator, *clawback, &solution)?;
                let solution_puzzle = Puzzle::parse(allocator, solution.puzzle);

                let mut result = InnerSpend {
                    clawback: Some(ClawbackInfo {
                        clawback: *clawback,
                        path,
                    }),
                    custody: None,
                };

                if path != ClawbackPath::PushThrough
                    && let Some(augmented_condition_puzzle) =
                        AugmentedConditionLayer::<NodePtr, Puzzle>::parse_puzzle(
                            allocator,
                            solution_puzzle,
                        )?
                {
                    let augmented_condition_solution =
                        AugmentedConditionLayer::<NodePtr, Puzzle>::parse_solution(
                            allocator,
                            solution.solution,
                        )?;

                    // This is checked before parsing the inner spend, rather than after, so that clawbacks nested
                    // many times over can't recurse once per level and overflow the stack.
                    if let Some(RevealedP2Puzzle::Clawback(_)) = reveals.p2_puzzle(
                        augmented_condition_puzzle
                            .inner_puzzle
                            .curried_puzzle_hash(),
                    ) {
                        return Err(DriverError::NestedClawback);
                    }

                    let inner_spend = parse_inner_spend_with_budget(
                        reveals,
                        allocator,
                        augmented_condition_puzzle.inner_puzzle,
                        augmented_condition_solution.inner_solution,
                        budget,
                    )?;

                    result.custody = inner_spend.custody;
                }

                Ok(result)
            }
            RevealedP2Puzzle::P2ConditionsOrSingleton {
                p2,
                fixed_path_version,
            } => {
                let solution = DelegatedPuzzleFeederSolution::<
                    NodePtr,
                    NodePtr,
                    OneOfNSolution<NodePtr, SingletonMemberSolution>,
                >::from_clvm(allocator, solution)?;

                let delegated_spend =
                    Spend::new(solution.delegated_puzzle, solution.delegated_solution);
                let conditions =
                    parse_delegated_spend_with_budget(allocator, delegated_spend, budget)?;

                Ok(InnerSpend {
                    clawback: None,
                    custody: Some(CustodyInfo::P2ConditionsOrSingleton(
                        P2ConditionsOrSingletonInfo {
                            launcher_id: p2.launcher_id,
                            nonce: p2.nonce,
                            conditions,
                            p2_puzzle_hash,
                            fixed_path_version: *fixed_path_version,
                        },
                    )),
                })
            }
            #[cfg(feature = "chip-0052")]
            RevealedP2Puzzle::PartialOffer(info) => {
                super::partial_offer::parse_partial_offer_spend(
                    reveals, allocator, info, solution, budget,
                )
            }
        }
    } else if <match_quote!(NodePtr)>::from_clvm(allocator, puzzle.ptr()).is_ok() {
        // A quoted puzzle whose conditions can't be clear signed is an error, rather than a puzzle that isn't
        // recognized, so that an asserted spend can't be left out of the transaction.
        let conditions = parse_delegated_spend_with_budget(
            allocator,
            Spend::new(puzzle.ptr(), solution),
            budget,
        )?;

        Ok(InnerSpend {
            clawback: None,
            custody: Some(CustodyInfo::DelegatedConditions(conditions)),
        })
    } else {
        Ok(InnerSpend {
            clawback: None,
            custody: None,
        })
    }
}

/// The leaf of the merkle tree that a [`P2OneOfManyLayer`] spend uses, as identified by its merkle proof. The revealed
/// puzzle must also hash to the leaf, since the merkle proof doesn't commit to it. Otherwise, the revealed puzzle
/// could differ from what's actually spent. Either mismatch returns [`DriverError::InvalidMerkleProof`].
pub(super) fn spent_leaf(
    allocator: &Allocator,
    merkle_tree: &MerkleTree,
    solution: &P2OneOfManySolution<NodePtr, NodePtr>,
) -> Result<Bytes32, DriverError> {
    let leaf = merkle_tree
        .leaves()
        .into_iter()
        .find(|&leaf| merkle_tree.proof(leaf).as_ref() == Some(&solution.merkle_proof))
        .ok_or(DriverError::InvalidMerkleProof)?;

    if Bytes32::from(tree_hash_ptr(allocator, solution.puzzle)) != leaf {
        return Err(DriverError::InvalidMerkleProof);
    }

    Ok(leaf)
}

pub(super) fn clawback_path(
    allocator: &Allocator,
    clawback: ClawbackV2,
    solution: &P2OneOfManySolution<NodePtr, NodePtr>,
) -> Result<ClawbackPath, DriverError> {
    let leaf = spent_leaf(allocator, &clawback.merkle_tree(), solution)?;
    Ok(if leaf == clawback.sender_path_hash() {
        ClawbackPath::Sender
    } else if leaf == clawback.receiver_path_hash() {
        ClawbackPath::Receiver
    } else {
        ClawbackPath::PushThrough
    })
}
