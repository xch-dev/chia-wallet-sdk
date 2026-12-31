use chia_protocol::{Bytes32, Coin, CoinSpend};
use chia_puzzle_types::singleton::{LauncherSolution, SingletonArgs, SingletonSolution};
use chia_puzzle_types::{EveProof, LineageProof, Proof};
use chia_puzzles::SINGLETON_LAUNCHER_HASH;
use chia_sdk_types::puzzles::StateSchedulerLayerSolution;
use clvm_traits::{FromClvm, ToClvm};
use clvm_utils::ToTreeHash;
use clvmr::{Allocator, NodePtr, serde::node_from_bytes};

use crate::{DriverError, Layer, Spend, SpendContext, StateSchedulerInfo};

/// A singleton that sends a fixed schedule of new states to another singleton.
///
/// Each spend sends the next state in the schedule to the receiver singleton, which must receive
/// the message in the same block (for example through a
/// [`DelegatedStateAction`](crate::DelegatedStateAction)). A spend is only valid once the entry's
/// timestamp is reached. See [`StateSchedulerInfo`] for how the puzzle is built.
///
/// # Example
///
/// Launch a scheduler and parse it from its launcher spend:
///
/// ```
/// use chia_protocol::Bytes32;
/// use chia_puzzles::SINGLETON_LAUNCHER_HASH;
/// use chia_sdk_driver::{
///     CatalogRegistryState, Launcher, SpendContext, StateScheduler, StateSchedulerInfo,
/// };
/// use chia_sdk_test::Simulator;
/// use clvmr::NodePtr;
///
/// let mut sim = Simulator::new();
/// let ctx = &mut SpendContext::new();
///
/// let receiver_launcher_id = Bytes32::new([1; 32]);
/// let schedule = vec![(
///     1_000,
///     CatalogRegistryState {
///         cat_maker_puzzle_hash: Bytes32::default(),
///         registration_price: 100,
///     },
/// )];
///
/// let launcher_coin = sim.new_coin(SINGLETON_LAUNCHER_HASH.into(), 1);
/// let launcher = Launcher::new(launcher_coin.parent_coin_info, 1);
/// let info = StateSchedulerInfo::new(
///     launcher.coin().coin_id(),
///     receiver_launcher_id,
///     schedule,
///     0,
///     Bytes32::new([2; 32]),
/// )?;
///
/// let (_, coin) = launcher.spend(ctx, info.inner_puzzle_hash().into(), info.to_hints(NodePtr::NIL))?;
/// let launcher_spend = ctx.take().remove(0);
/// sim.spend_coins(vec![launcher_spend.clone()], &[])?;
///
/// let scheduler = StateScheduler::<CatalogRegistryState>::from_launcher_spend(ctx, &launcher_spend)?
///     .expect("state scheduler");
/// assert_eq!(scheduler.coin, coin);
/// assert_eq!(scheduler.info, info);
///
/// // The only scheduled state ends the schedule, so there is no next scheduler coin.
/// assert!(scheduler.child().is_none());
/// # Ok::<(), anyhow::Error>(())
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StateScheduler<S>
where
    S: ToTreeHash + Clone + ToClvm<Allocator> + FromClvm<Allocator>,
{
    /// The current scheduler coin.
    pub coin: Coin,
    /// The proof needed to spend the singleton.
    pub proof: Proof,

    /// The schedule and current generation.
    pub info: StateSchedulerInfo<S>,
}

impl<S> StateScheduler<S>
where
    S: ToTreeHash + Clone + ToClvm<Allocator> + FromClvm<Allocator>,
{
    /// Creates a new [`StateScheduler`].
    pub fn new(coin: Coin, proof: Proof, info: StateSchedulerInfo<S>) -> Self {
        Self { coin, proof, info }
    }

    /// Returns the next scheduler coin, created by spending this one.
    ///
    /// Returns [`None`] if this is the last generation, since its spend leaves the schedule and
    /// takes on the final puzzle hash.
    pub fn child(&self) -> Option<Self> {
        // check for both self.info.generation and self.info.generation + 1 to be < self.info.state_schedule.len()
        if self.info.generation + 1 >= self.info.state_schedule.len() {
            return None;
        }

        let child_proof = Proof::Lineage(LineageProof {
            parent_parent_coin_info: self.coin.parent_coin_info,
            parent_inner_puzzle_hash: self.info.inner_puzzle_hash().into(),
            parent_amount: self.coin.amount,
        });

        let child_info = self.info.clone().with_generation(self.info.generation + 1);
        let child_inner_puzzle_hash = child_info.inner_puzzle_hash();

        Some(Self {
            coin: Coin::new(
                self.coin.coin_id(),
                SingletonArgs::curry_tree_hash(self.info.launcher_id, child_inner_puzzle_hash)
                    .into(),
                1,
            ),
            proof: child_proof,
            info: child_info,
        })
    }

    /// Spends the scheduler, sending the current generation's state to the receiver singleton.
    ///
    /// `other_singleton_inner_puzzle_hash` is the receiver's inner puzzle hash at the time of the
    /// spend. The receiver must be spent in the same block and receive the message, and the spend
    /// is only valid after the scheduled timestamp.
    ///
    /// # Panics
    ///
    /// Panics if the generation is past the end of the schedule.
    pub fn spend(
        self,
        ctx: &mut SpendContext,
        other_singleton_inner_puzzle_hash: Bytes32,
    ) -> Result<(), DriverError> {
        let lineage_proof = self.proof;
        let coin = self.coin;

        let layers = self.info.into_layers();

        let puzzle = layers.construct_puzzle(ctx)?;
        let solution = layers.construct_solution(
            ctx,
            SingletonSolution {
                lineage_proof,
                amount: coin.amount,
                inner_solution: StateSchedulerLayerSolution {
                    other_singleton_inner_puzzle_hash,
                    inner_solution: (),
                },
            },
        )?;

        ctx.spend(coin, Spend::new(puzzle, solution))?;

        Ok(())
    }

    /// Parses the eve scheduler created by a launcher spend with [`StateSchedulerLauncherHints`](crate::StateSchedulerLauncherHints).
    ///
    /// Returns [`None`] if the coin isn't a launcher or the hints don't match the launched singleton,
    /// and an error if the launcher solution doesn't contain valid hints.
    pub fn from_launcher_spend(
        ctx: &mut SpendContext,
        launcher_spend: &CoinSpend,
    ) -> Result<Option<Self>, DriverError> {
        if launcher_spend.coin.puzzle_hash != SINGLETON_LAUNCHER_HASH.into() {
            return Ok(None);
        }

        let solution = node_from_bytes(ctx, &launcher_spend.solution)?;
        let solution = ctx.extract::<LauncherSolution<NodePtr>>(solution)?;

        let Some((info, _other_hints)) =
            StateSchedulerInfo::from_launcher_solution::<NodePtr>(ctx, solution)?
        else {
            return Ok(None);
        };

        let new_coin = Coin::new(
            launcher_spend.coin.coin_id(),
            SingletonArgs::curry_tree_hash(info.launcher_id, info.inner_puzzle_hash()).into(),
            1,
        );

        Ok(Some(Self::new(
            new_coin,
            Proof::Eve(EveProof {
                parent_parent_coin_info: launcher_spend.coin.parent_coin_info,
                parent_amount: launcher_spend.coin.amount,
            }),
            info,
        )))
    }
}

#[cfg(test)]
mod tests {
    use chia_puzzle_types::Memos;
    use chia_sdk_test::{Simulator, expect_spend};
    use chia_sdk_types::Conditions;
    use clvmr::NodePtr;

    use crate::{
        CatalogRegistryState, Launcher, SingletonLayer, StateSchedulerLauncherHints,
        XchandlesRegistryReceivedMessagePrefix,
    };

    use super::*;

    fn mock_state(generator: u8) -> CatalogRegistryState {
        CatalogRegistryState {
            cat_maker_puzzle_hash: Bytes32::new([generator; 32]),
            registration_price: u64::from(generator) * 1000,
        }
    }

    fn spend_with_receiver(
        ctx: &mut SpendContext,
        state_scheduler: &StateScheduler<CatalogRegistryState>,
        other_singleton_coin: Coin,
        other_singleton_launcher: Coin,
        other_singleton_inner_puzzle: NodePtr,
        other_singleton_inner_puzzle_hash: Bytes32,
        new_state: &CatalogRegistryState,
    ) -> anyhow::Result<()> {
        state_scheduler
            .clone()
            .spend(ctx, other_singleton_inner_puzzle_hash)?;

        let spends = ctx.take();
        assert_eq!(spends.len(), 1);
        ctx.insert(spends[0].clone());

        let other_singleton = SingletonLayer::<NodePtr>::new(
            other_singleton_launcher.coin_id(),
            other_singleton_inner_puzzle,
        );
        let state_scheduler_puzzle_hash_ptr = ctx.alloc(&state_scheduler.coin.puzzle_hash)?;
        let other_singleton_inner_solution = ctx.alloc(
            &Conditions::new()
                .receive_message(
                    18,
                    XchandlesRegistryReceivedMessagePrefix::update_state(new_state.tree_hash())
                        .into(),
                    vec![state_scheduler_puzzle_hash_ptr],
                )
                .create_coin(other_singleton_inner_puzzle_hash, 1, Memos::None),
        )?;
        let other_singleton_spend = other_singleton.construct_spend(
            ctx,
            SingletonSolution {
                lineage_proof: Proof::Eve(EveProof {
                    parent_parent_coin_info: other_singleton_launcher.parent_coin_info,
                    parent_amount: other_singleton_launcher.amount,
                }),
                amount: 1,
                inner_solution: other_singleton_inner_solution,
            },
        )?;

        ctx.spend(other_singleton_coin, other_singleton_spend)?;
        Ok(())
    }

    #[test]
    fn test_scheduler_rejects_before_required_timestamp() -> anyhow::Result<()> {
        let ctx = &mut SpendContext::new();
        let mut sim = Simulator::new();

        let required_timestamp = 5_000u64;
        let schedule = vec![(required_timestamp, mock_state(0))];
        let final_puzzle_hash = "yakuhito".tree_hash().into();

        let other_singleton_inner_puzzle = ctx.alloc(&1)?;
        let other_singleton_inner_puzzle_hash = ctx.tree_hash(other_singleton_inner_puzzle);

        let other_singleton_launcher = sim.new_coin(SINGLETON_LAUNCHER_HASH.into(), 1);
        let other_launcher = Launcher::new(other_singleton_launcher.parent_coin_info, 1);
        let (_conds, other_singleton_coin) =
            other_launcher.spend(ctx, other_singleton_inner_puzzle_hash.into(), ())?;
        sim.spend_coins(ctx.take(), &[])?;

        let launcher_coin = sim.new_coin(SINGLETON_LAUNCHER_HASH.into(), 1);
        let launcher = Launcher::new(launcher_coin.parent_coin_info, 1);
        let first_coin_info = StateSchedulerInfo::new(
            launcher_coin.coin_id(),
            other_singleton_launcher.coin_id(),
            schedule.clone(),
            0,
            final_puzzle_hash,
        )?;
        let (_conds, _) = launcher.spend(
            ctx,
            first_coin_info.inner_puzzle_hash().into(),
            StateSchedulerLauncherHints {
                my_launcher_id: launcher_coin.coin_id(),
                receiver_singleton_launcher_id: other_singleton_launcher.coin_id(),
                final_puzzle_hash,
                state_schedule: schedule.clone(),
                final_puzzle_hash_hints: NodePtr::NIL,
            },
        )?;
        let spends = ctx.take();
        let state_scheduler_launcher_spend = spends[0].clone();
        ctx.insert(state_scheduler_launcher_spend.clone());
        sim.spend_coins(ctx.take(), &[])?;

        let state_scheduler =
            StateScheduler::from_launcher_spend(ctx, &state_scheduler_launcher_spend)?.unwrap();

        sim.set_next_timestamp(required_timestamp - 1)?;
        spend_with_receiver(
            ctx,
            &state_scheduler,
            other_singleton_coin,
            other_singleton_launcher,
            other_singleton_inner_puzzle,
            other_singleton_inner_puzzle_hash.into(),
            &schedule[0].1,
        )?;
        expect_spend(sim.spend_coins(ctx.take(), &[]), false);

        Ok(())
    }

    #[test]
    fn test_scheduler_accepts_at_required_timestamp() -> anyhow::Result<()> {
        let ctx = &mut SpendContext::new();
        let mut sim = Simulator::new();

        let required_timestamp = 5_000u64;
        let schedule = vec![(required_timestamp, mock_state(0))];
        let final_puzzle_hash = "yakuhito".tree_hash().into();

        let other_singleton_inner_puzzle = ctx.alloc(&1)?;
        let other_singleton_inner_puzzle_hash = ctx.tree_hash(other_singleton_inner_puzzle);

        let other_singleton_launcher = sim.new_coin(SINGLETON_LAUNCHER_HASH.into(), 1);
        let other_launcher = Launcher::new(other_singleton_launcher.parent_coin_info, 1);
        let (_conds, other_singleton_coin) =
            other_launcher.spend(ctx, other_singleton_inner_puzzle_hash.into(), ())?;
        sim.spend_coins(ctx.take(), &[])?;

        let launcher_coin = sim.new_coin(SINGLETON_LAUNCHER_HASH.into(), 1);
        let launcher = Launcher::new(launcher_coin.parent_coin_info, 1);
        let first_coin_info = StateSchedulerInfo::new(
            launcher_coin.coin_id(),
            other_singleton_launcher.coin_id(),
            schedule.clone(),
            0,
            final_puzzle_hash,
        )?;
        let (_conds, _) = launcher.spend(
            ctx,
            first_coin_info.inner_puzzle_hash().into(),
            StateSchedulerLauncherHints {
                my_launcher_id: launcher_coin.coin_id(),
                receiver_singleton_launcher_id: other_singleton_launcher.coin_id(),
                final_puzzle_hash,
                state_schedule: schedule.clone(),
                final_puzzle_hash_hints: NodePtr::NIL,
            },
        )?;
        let spends = ctx.take();
        let state_scheduler_launcher_spend = spends[0].clone();
        ctx.insert(state_scheduler_launcher_spend.clone());
        sim.spend_coins(ctx.take(), &[])?;

        let state_scheduler =
            StateScheduler::from_launcher_spend(ctx, &state_scheduler_launcher_spend)?.unwrap();

        sim.set_next_timestamp(required_timestamp)?;
        sim.create_block();
        spend_with_receiver(
            ctx,
            &state_scheduler,
            other_singleton_coin,
            other_singleton_launcher,
            other_singleton_inner_puzzle,
            other_singleton_inner_puzzle_hash.into(),
            &schedule[0].1,
        )?;
        expect_spend(sim.spend_coins(ctx.take(), &[]), true);

        Ok(())
    }

    #[test]
    fn test_scheduler_accepts_after_required_timestamp() -> anyhow::Result<()> {
        let ctx = &mut SpendContext::new();
        let mut sim = Simulator::new();

        let required_timestamp = 5_000u64;
        let schedule = vec![(required_timestamp, mock_state(0))];
        let final_puzzle_hash = "yakuhito".tree_hash().into();

        let other_singleton_inner_puzzle = ctx.alloc(&1)?;
        let other_singleton_inner_puzzle_hash = ctx.tree_hash(other_singleton_inner_puzzle);

        let other_singleton_launcher = sim.new_coin(SINGLETON_LAUNCHER_HASH.into(), 1);
        let other_launcher = Launcher::new(other_singleton_launcher.parent_coin_info, 1);
        let (_conds, other_singleton_coin) =
            other_launcher.spend(ctx, other_singleton_inner_puzzle_hash.into(), ())?;
        sim.spend_coins(ctx.take(), &[])?;

        let launcher_coin = sim.new_coin(SINGLETON_LAUNCHER_HASH.into(), 1);
        let launcher = Launcher::new(launcher_coin.parent_coin_info, 1);
        let first_coin_info = StateSchedulerInfo::new(
            launcher_coin.coin_id(),
            other_singleton_launcher.coin_id(),
            schedule.clone(),
            0,
            final_puzzle_hash,
        )?;
        let (_conds, _) = launcher.spend(
            ctx,
            first_coin_info.inner_puzzle_hash().into(),
            StateSchedulerLauncherHints {
                my_launcher_id: launcher_coin.coin_id(),
                receiver_singleton_launcher_id: other_singleton_launcher.coin_id(),
                final_puzzle_hash,
                state_schedule: schedule.clone(),
                final_puzzle_hash_hints: NodePtr::NIL,
            },
        )?;
        let spends = ctx.take();
        let state_scheduler_launcher_spend = spends[0].clone();
        ctx.insert(state_scheduler_launcher_spend.clone());
        sim.spend_coins(ctx.take(), &[])?;

        let state_scheduler =
            StateScheduler::from_launcher_spend(ctx, &state_scheduler_launcher_spend)?.unwrap();

        sim.set_next_timestamp(required_timestamp + 100)?;
        sim.create_block();
        spend_with_receiver(
            ctx,
            &state_scheduler,
            other_singleton_coin,
            other_singleton_launcher,
            other_singleton_inner_puzzle,
            other_singleton_inner_puzzle_hash.into(),
            &schedule[0].1,
        )?;
        expect_spend(sim.spend_coins(ctx.take(), &[]), true);

        Ok(())
    }

    #[test]
    fn test_price_scheduler_progression() -> anyhow::Result<()> {
        let ctx = &mut SpendContext::new();
        let mut sim = Simulator::new();

        let schedule = vec![
            (1000, mock_state(0)),
            (2000, mock_state(1)),
            (3000, mock_state(2)),
            (4000, mock_state(3)),
        ];
        let final_puzzle_hash = "yakuhito".tree_hash().into();

        let other_singleton_inner_puzzle = ctx.alloc(&1)?;
        let other_singleton_inner_puzzle_hash = ctx.tree_hash(other_singleton_inner_puzzle);

        let other_singleton_launcher = sim.new_coin(SINGLETON_LAUNCHER_HASH.into(), 1);
        let other_launcher = Launcher::new(other_singleton_launcher.parent_coin_info, 1);
        let (_conds, mut other_singleton_coin) =
            other_launcher.spend(ctx, other_singleton_inner_puzzle_hash.into(), ())?;

        sim.spend_coins(ctx.take(), &[])?;

        let launcher_coin = sim.new_coin(SINGLETON_LAUNCHER_HASH.into(), 1);
        let launcher = Launcher::new(launcher_coin.parent_coin_info, 1);

        let first_coin_info = StateSchedulerInfo::new(
            launcher_coin.coin_id(),
            other_singleton_launcher.coin_id(),
            schedule.clone(),
            0,
            final_puzzle_hash,
        )?;
        let (_conds, state_scheduler_coin) = launcher.spend(
            ctx,
            first_coin_info.inner_puzzle_hash().into(),
            StateSchedulerLauncherHints {
                my_launcher_id: launcher_coin.coin_id(),
                receiver_singleton_launcher_id: other_singleton_launcher.coin_id(),
                final_puzzle_hash,
                state_schedule: schedule.clone(),
                final_puzzle_hash_hints: NodePtr::NIL,
            },
        )?;

        let spends = ctx.take();
        assert_eq!(spends.len(), 1);
        let state_scheduler_launcher_spend = spends[0].clone();
        ctx.insert(state_scheduler_launcher_spend.clone());

        sim.spend_coins(ctx.take(), &[])?;

        let mut state_scheduler =
            StateScheduler::from_launcher_spend(ctx, &state_scheduler_launcher_spend)?.unwrap();
        assert_eq!(state_scheduler.info, first_coin_info);
        assert_eq!(state_scheduler.coin, state_scheduler_coin);

        let mut other_singleton_coin_parent = other_singleton_coin;
        for (index, (timestamp, new_state)) in schedule.iter().enumerate() {
            sim.set_next_timestamp(*timestamp)?;
            sim.create_block();

            state_scheduler
                .clone()
                .spend(ctx, other_singleton_inner_puzzle_hash.into())?;

            let spends = ctx.take();
            assert_eq!(spends.len(), 1);
            let state_scheduler_spend = spends[0].clone();
            ctx.insert(state_scheduler_spend.clone());

            let other_singleton = SingletonLayer::<NodePtr>::new(
                other_singleton_launcher.coin_id(),
                other_singleton_inner_puzzle,
            );
            let other_singleton_lp = if index == 0 {
                Proof::Eve(EveProof {
                    parent_parent_coin_info: other_singleton_launcher.parent_coin_info,
                    parent_amount: other_singleton_launcher.amount,
                })
            } else {
                Proof::Lineage(LineageProof {
                    parent_parent_coin_info: other_singleton_coin_parent.parent_coin_info,
                    parent_inner_puzzle_hash: other_singleton_inner_puzzle_hash.into(),
                    parent_amount: other_singleton_coin_parent.amount,
                })
            };
            let state_scheduler_puzzle_hash_ptr = ctx.alloc(&state_scheduler.coin.puzzle_hash)?;
            let other_singleton_inner_solution = ctx.alloc(
                &Conditions::new()
                    .receive_message(
                        18,
                        XchandlesRegistryReceivedMessagePrefix::update_state(new_state.tree_hash())
                            .into(),
                        vec![state_scheduler_puzzle_hash_ptr],
                    )
                    .create_coin(other_singleton_inner_puzzle_hash.into(), 1, Memos::None),
            )?;
            let other_singleton_spend = other_singleton.construct_spend(
                ctx,
                SingletonSolution {
                    lineage_proof: other_singleton_lp,
                    amount: 1,
                    inner_solution: other_singleton_inner_solution,
                },
            )?;

            ctx.spend(other_singleton_coin, other_singleton_spend)?;
            other_singleton_coin_parent = other_singleton_coin;
            other_singleton_coin = Coin::new(
                other_singleton_coin.coin_id(),
                other_singleton_coin.puzzle_hash,
                1,
            );

            sim.spend_coins(ctx.take(), &[])?;

            if index < schedule.len() - 1 {
                state_scheduler = state_scheduler.child().unwrap();

                assert_eq!(state_scheduler.info.state_schedule, schedule);
                assert_eq!(state_scheduler.info.generation, index + 1);
            } else {
                break;
            }
        }

        Ok(())
    }
}
