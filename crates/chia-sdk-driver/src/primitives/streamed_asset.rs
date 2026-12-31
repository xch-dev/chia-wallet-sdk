use crate::{CatLayer, CostBudget, DriverError, HashedPtr, Layer, Puzzle, Spend, SpendContext};
use chia_consensus::make_aggsig_final_message::u64_to_bytes;
use chia_protocol::{Bytes, Bytes32, Coin, CoinSpend};
use chia_puzzle_types::{
    CoinProof, LineageProof, Memos,
    cat::{CatArgs, CatSolution},
};
use chia_sdk_types::Condition;
use chia_sha2::Sha256;
use clvm_traits::FromClvm;
use clvm_utils::TreeHash;
use clvmr::{Allocator, NodePtr, op_utils::u64_from_bytes};

use crate::{StreamLayer, StreamPuzzleSolution};

/// Information needed to construct the [`StreamLayer`] puzzle of a [`StreamedAsset`].
///
/// A streaming puzzle releases its amount to the recipient linearly over time, between the
/// [`last_payment_time`](Self::last_payment_time) and the [`end_time`](Self::end_time).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamingPuzzleInfo {
    /// The puzzle hash that receives the streamed payments, and that must authorize each claim.
    pub recipient: Bytes32,
    /// The puzzle hash that can claw back the unpaid amount, if any.
    pub clawback_ph: Option<Bytes32>,
    /// The timestamp at which the full amount has been streamed.
    pub end_time: u64,
    /// The timestamp up to which the recipient has already been paid.
    pub last_payment_time: u64,
}

impl StreamingPuzzleInfo {
    /// Creates a new [`StreamingPuzzleInfo`] from its fields.
    pub fn new(
        recipient: Bytes32,
        clawback_ph: Option<Bytes32>,
        end_time: u64,
        last_payment_time: u64,
    ) -> Self {
        Self {
            recipient,
            clawback_ph,
            end_time,
            last_payment_time,
        }
    }

    /// Clamps the payment time to the end time of the stream, since nothing more can be paid after it.
    ///
    /// Returns an error if the payment time is before the last payment time, or if the stream has
    /// already ended (in which case there is nothing left to pay and the puzzle can't be spent).
    pub fn clamp_payment_time(&self, payment_time: u64) -> Result<u64, DriverError> {
        if self.end_time <= self.last_payment_time || payment_time < self.last_payment_time {
            return Err(DriverError::InvalidStreamPaymentTime);
        }

        Ok(payment_time.min(self.end_time))
    }

    /// Calculates the amount paid to the recipient if the coin is spent at the given payment time.
    /// The payment time is clamped to the end time, so the amount will never exceed the coin amount.
    pub fn amount_to_be_paid(
        &self,
        my_coin_amount: u64,
        payment_time: u64,
    ) -> Result<u64, DriverError> {
        let payment_time = self.clamp_payment_time(payment_time)?;

        // LAST_PAYMENT_TIME + (to_pay * (END_TIME - LAST_PAYMENT_TIME) / my_amount) = payment_time
        // to_pay = my_amount * (payment_time - LAST_PAYMENT_TIME) / (END_TIME - LAST_PAYMENT_TIME)
        // The intermediate product can exceed u64, so it's calculated as u128 like the puzzle would.
        let to_pay = u128::from(my_coin_amount) * u128::from(payment_time - self.last_payment_time)
            / u128::from(self.end_time - self.last_payment_time);

        u64::try_from(to_pay).map_err(|_| DriverError::AmountOverflow)
    }

    /// Calculates the hint that the streaming puzzle adds to the coin it recreates after each payment,
    /// which is the SHA-256 hash of `"s"` followed by the recipient puzzle hash.
    pub fn get_hint(recipient: Bytes32) -> Bytes32 {
        let mut s = Sha256::new();
        s.update(b"s");
        s.update(recipient.as_slice());
        s.finalize().into()
    }

    /// Returns the memos to use when creating the first (eve) streaming coin, so that it can be parsed
    /// with [`StreamingPuzzleInfo::from_memos`].
    ///
    /// The memos are the recipient (which doubles as the hint), the clawback puzzle hash (or an
    /// empty value), the last payment time, and the end time.
    pub fn get_launch_hints(&self) -> Vec<Bytes> {
        let hint: Bytes = self.recipient.into();
        let clawback_ph: Bytes = if let Some(clawback_ph) = self.clawback_ph {
            clawback_ph.into()
        } else {
            Bytes::new(vec![])
        };
        let second_memo = u64_to_bytes(self.last_payment_time);
        let third_memo = u64_to_bytes(self.end_time);

        vec![hint, clawback_ph, second_memo.into(), third_memo.into()]
    }

    /// Returns a copy of this info with a different last payment time.
    #[must_use]
    pub fn with_last_payment_time(self, last_payment_time: u64) -> Self {
        Self {
            last_payment_time,
            ..self
        }
    }

    /// Parses a [`StreamingPuzzleInfo`] from a [`StreamLayer`] puzzle, or returns [`None`] if it isn't one.
    pub fn parse(allocator: &Allocator, puzzle: Puzzle) -> Result<Option<Self>, DriverError> {
        let Some(layer) = StreamLayer::parse_puzzle(allocator, puzzle)? else {
            return Ok(None);
        };

        Ok(Some(Self::from_layer(layer)))
    }

    /// Converts this info into a [`StreamLayer`].
    pub fn into_layer(self) -> StreamLayer {
        StreamLayer::new(
            self.recipient,
            self.clawback_ph,
            self.end_time,
            self.last_payment_time,
        )
    }

    /// Creates a [`StreamingPuzzleInfo`] from a [`StreamLayer`].
    pub fn from_layer(layer: StreamLayer) -> Self {
        Self {
            recipient: layer.recipient,
            clawback_ph: layer.clawback_ph,
            end_time: layer.end_time,
            last_payment_time: layer.last_payment_time,
        }
    }

    /// Calculates the hash of the streaming puzzle, which is the inner puzzle hash for CATs.
    pub fn inner_puzzle_hash(&self) -> TreeHash {
        self.into_layer().puzzle_hash()
    }

    /// Parses a [`StreamingPuzzleInfo`] from the memos of a `CREATE_COIN` condition.
    ///
    /// Accepts the four memos from [`StreamingPuzzleInfo::get_launch_hints`], optionally preceded
    /// by one extra memo, which is ignored. Returns [`None`] if the memos don't have that shape.
    pub fn from_memos(memos: &[Bytes]) -> Result<Option<Self>, DriverError> {
        if memos.len() < 4 || memos.len() > 5 {
            return Ok(None);
        }

        let (recipient, clawback_ph, last_payment_time, end_time): (
            Bytes32,
            Option<Bytes32>,
            u64,
            u64,
        ) = if memos.len() == 4 {
            let Ok(recipient_b64): Result<Bytes32, _> = memos[0].clone().try_into() else {
                return Ok(None);
            };
            let clawback_ph_b64: Option<Bytes32> = if memos[1].is_empty() {
                None
            } else {
                let b32: Result<Bytes32, _> = memos[1].clone().try_into();
                if let Ok(b32) = b32 {
                    Some(b32)
                } else {
                    return Ok(None);
                }
            };
            (
                recipient_b64,
                clawback_ph_b64,
                u64_from_bytes(&memos[2]),
                u64_from_bytes(&memos[3]),
            )
        } else {
            let Ok(recipient_b64): Result<Bytes32, _> = memos[1].clone().try_into() else {
                return Ok(None);
            };
            let clawback_ph_b64: Option<Bytes32> = if memos[2].is_empty() {
                None
            } else {
                let b32: Result<Bytes32, _> = memos[2].clone().try_into();
                if let Ok(b32) = b32 {
                    Some(b32)
                } else {
                    return Ok(None);
                }
            };
            (
                recipient_b64,
                clawback_ph_b64,
                u64_from_bytes(&memos[3]),
                u64_from_bytes(&memos[4]),
            )
        };

        Ok(Some(Self::new(
            recipient,
            clawback_ph,
            end_time,
            last_payment_time,
        )))
    }
}

/// An XCH or CAT coin locked by a streaming puzzle, which pays its amount out to a recipient over time.
///
/// Each spend pays the recipient the amount that has vested since the last payment, and recreates
/// the coin with the remainder (unless nothing is left). Claims must be authorized by a message from
/// the recipient. If a clawback puzzle hash is set, it can authorize a clawback spend instead, after
/// which the stream is not recreated.
#[derive(Debug, Clone, PartialEq, Eq)]
#[must_use]
pub struct StreamedAsset {
    /// The streaming coin.
    pub coin: Coin,
    /// The asset id if this is a CAT, or [`None`] for XCH.
    pub asset_id: Option<Bytes32>,
    /// The lineage proof of the coin, which is required for CATs.
    pub proof: Option<LineageProof>,
    /// The information needed to construct the streaming puzzle.
    pub info: StreamingPuzzleInfo,
}

impl StreamedAsset {
    /// Creates a streamed CAT.
    pub fn cat(
        coin: Coin,
        asset_id: Bytes32,
        proof: LineageProof,
        info: StreamingPuzzleInfo,
    ) -> Self {
        Self {
            coin,
            asset_id: Some(asset_id),
            proof: Some(proof),
            info,
        }
    }

    /// Creates a streamed XCH coin.
    pub fn xch(coin: Coin, info: StreamingPuzzleInfo) -> Self {
        Self {
            coin,
            asset_id: None,
            proof: None,
            info,
        }
    }

    /// Constructs the full puzzle of the coin, including the CAT layer for CATs.
    pub fn construct_puzzle(&self, ctx: &mut SpendContext) -> Result<NodePtr, DriverError> {
        let inner_layer = self.info.into_layer();
        if let Some(asset_id) = self.asset_id {
            CatLayer::new(asset_id, inner_layer).construct_puzzle(ctx)
        } else {
            inner_layer.construct_puzzle(ctx)
        }
    }

    /// Constructs the solution that pays out the amount vested at `payment_time`, or claws back
    /// the stream if `clawback` is set.
    ///
    /// The payment time is clamped to the end time (see [`StreamingPuzzleInfo::clamp_payment_time`]).
    /// The spend must be authorized by a message containing the clamped payment time, sent from the
    /// recipient (or the clawback puzzle hash). CATs are spent in a ring of one, and require a
    /// lineage proof.
    pub fn construct_solution(
        &self,
        ctx: &mut SpendContext,
        payment_time: u64,
        clawback: bool,
    ) -> Result<NodePtr, DriverError> {
        let inner_layer = self.info.into_layer();

        // The payment time is curried into the next coin, so it must match the amount paid.
        let payment_time = self.info.clamp_payment_time(payment_time)?;

        let inner_solution = StreamPuzzleSolution {
            my_amount: self.coin.amount,
            payment_time,
            to_pay: self
                .info
                .amount_to_be_paid(self.coin.amount, payment_time)?,
            clawback,
        };

        if let Some(asset_id) = self.asset_id {
            CatLayer::new(asset_id, inner_layer).construct_solution(
                ctx,
                CatSolution {
                    inner_puzzle_solution: inner_solution,
                    lineage_proof: Some(self.proof.ok_or(DriverError::Custom(
                        "Missing lineage proof for CAT steam".to_string(),
                    ))?),
                    prev_coin_id: self.coin.coin_id(),
                    this_coin_info: self.coin,
                    next_coin_proof: CoinProof {
                        parent_coin_info: self.coin.parent_coin_info,
                        inner_puzzle_hash: self.info.inner_puzzle_hash().into(),
                        amount: self.coin.amount,
                    },
                    prev_subtotal: 0,
                    extra_delta: 0,
                },
            )
        } else {
            inner_layer.construct_solution(ctx, inner_solution)
        }
    }

    /// Spends the coin and adds it to the [`SpendContext`]. See [`StreamedAsset::construct_solution`].
    pub fn spend(
        &self,
        ctx: &mut SpendContext,
        payment_time: u64,
        clawback: bool,
    ) -> Result<(), DriverError> {
        let puzzle = self.construct_puzzle(ctx)?;
        let solution = self.construct_solution(ctx, payment_time, clawback)?;

        ctx.spend(self.coin, Spend::new(puzzle, solution))
    }

    /// Parses the streamed asset created by a parent coin spend.
    ///
    /// The parent can either be a streaming coin, or a coin that created an eve streaming coin with
    /// the memos from [`StreamingPuzzleInfo::get_launch_hints`]. Returns a tuple of:
    /// - The child [`StreamedAsset`], or [`None`] if there is none (such as after the final payment).
    /// - Whether the parent was clawed back.
    /// - If it was clawed back, the amount that was paid to the recipient in that spend. Otherwise, 0.
    pub fn from_parent_spend(
        ctx: &mut SpendContext,
        coin_spend: &CoinSpend,
    ) -> Result<(Option<Self>, bool, u64), DriverError> {
        let parent_coin = coin_spend.coin;
        let parent_puzzle_ptr = ctx.alloc(&coin_spend.puzzle_reveal)?;
        let parent_puzzle = Puzzle::from_clvm(ctx, parent_puzzle_ptr)?;
        let parent_solution = ctx.alloc(&coin_spend.solution)?;

        if let Some((asset_id, proof, streaming_layer, streaming_solution)) =
            if let Ok(Some(layers)) = CatLayer::<StreamLayer>::parse_puzzle(ctx, parent_puzzle) {
                // parent is CAT streaming coin

                Some((
                    Some(layers.asset_id),
                    Some(LineageProof {
                        parent_parent_coin_info: parent_coin.parent_coin_info,
                        parent_inner_puzzle_hash: layers.inner_puzzle.puzzle_hash().into(),
                        parent_amount: parent_coin.amount,
                    }),
                    layers.inner_puzzle,
                    ctx.extract::<CatSolution<StreamPuzzleSolution>>(parent_solution)?
                        .inner_puzzle_solution,
                ))
            } else if let Ok(Some(layer)) = StreamLayer::parse_puzzle(ctx, parent_puzzle) {
                Some((
                    None,
                    None,
                    layer,
                    ctx.extract::<StreamPuzzleSolution>(parent_solution)?,
                ))
            } else {
                None
            }
        {
            if streaming_solution.clawback {
                return Ok((None, true, streaming_solution.to_pay));
            }

            let new_amount = parent_coin
                .amount
                .checked_sub(streaming_solution.to_pay)
                .ok_or(DriverError::InsufficientFunds)?;

            // The final payment doesn't recreate the streaming coin.
            if new_amount == 0 {
                return Ok((None, false, 0));
            }

            let new_inner_layer = StreamLayer::new(
                streaming_layer.recipient,
                streaming_layer.clawback_ph,
                streaming_layer.end_time,
                streaming_solution.payment_time,
            );
            let new_puzzle_hash = if let Some(asset_id) = asset_id {
                CatArgs::curry_tree_hash(asset_id, new_inner_layer.puzzle_hash())
            } else {
                new_inner_layer.puzzle_hash()
            };

            return Ok((
                Some(Self {
                    coin: Coin::new(parent_coin.coin_id(), new_puzzle_hash.into(), new_amount),
                    asset_id,
                    proof,
                    // last payment time should've been updated by the spend
                    info: StreamingPuzzleInfo::from_layer(streaming_layer)
                        .with_last_payment_time(streaming_solution.payment_time),
                }),
                false,
                0,
            ));
        }

        // if parent is not CAT/XCH streaming coin,
        // check if parent created eve streaming asset
        let parent_puzzle_ptr = parent_puzzle.ptr();
        let mut budget = CostBudget::for_runs(1);
        let conds = budget.run_conditions(ctx, parent_puzzle_ptr, parent_solution)?;

        let (asset_id, proof) = if let Ok(Some(parent_layer)) =
            CatLayer::<HashedPtr>::parse_puzzle(ctx, parent_puzzle)
        {
            (
                Some(parent_layer.asset_id),
                Some(LineageProof {
                    parent_parent_coin_info: parent_coin.parent_coin_info,
                    parent_inner_puzzle_hash: parent_layer.inner_puzzle.tree_hash().into(),
                    parent_amount: parent_coin.amount,
                }),
            )
        } else {
            (None, None)
        };

        for cond in conds {
            let Condition::CreateCoin(cc) = cond else {
                continue;
            };

            let Memos::Some(memos) = cc.memos else {
                continue;
            };

            let memos = budget.parse_atoms(ctx, memos)?;
            let Some(candidate_info) = StreamingPuzzleInfo::from_memos(&memos)? else {
                continue;
            };
            let candidate_inner_puzzle_hash = candidate_info.inner_puzzle_hash();
            let candidate_puzzle_hash = if let Some(asset_id) = asset_id {
                CatArgs::curry_tree_hash(asset_id, candidate_inner_puzzle_hash)
            } else {
                candidate_inner_puzzle_hash
            };

            if cc.puzzle_hash != candidate_puzzle_hash.into() {
                continue;
            }

            return Ok((
                Some(Self {
                    coin: Coin::new(
                        parent_coin.coin_id(),
                        candidate_puzzle_hash.into(),
                        cc.amount,
                    ),
                    asset_id,
                    proof,
                    info: candidate_info,
                }),
                false,
                0,
            ));
        }

        Ok((None, false, 0))
    }
}

#[cfg(test)]
mod tests {
    use std::slice;

    use chia_protocol::Bytes;
    use chia_sdk_test::{Benchmark, Simulator};
    use chia_sdk_types::Conditions;
    use clvm_utils::tree_hash;
    use clvmr::serde::node_from_bytes;
    use rstest::rstest;

    use clvm_utils::CurriedProgram;

    use crate::{
        Cat, CatSpend, FungibleAsset, STREAM_PUZZLE, STREAM_PUZZLE_HASH, SpendWithConditions,
        StandardLayer, StreamPuzzle1stCurryArgs, StreamPuzzle2ndCurryArgs,
    };

    use super::*;

    #[test]
    fn test_puzzle_hash() {
        let mut allocator = Allocator::new();

        let ptr = node_from_bytes(&mut allocator, &STREAM_PUZZLE).unwrap();
        assert_eq!(tree_hash(&allocator, ptr), STREAM_PUZZLE_HASH);
    }

    #[rstest]
    fn test_streamed_asset(#[values(true, false)] xch_stream: bool) -> anyhow::Result<()> {
        let mut ctx = SpendContext::new();
        let mut sim = Simulator::new();
        let mut benchmark = Benchmark::new(format!(
            "Streamed {}",
            if xch_stream { "XCH" } else { "CAT" }
        ));

        let claim_intervals = [1000, 2000, 500, 1000, 10];
        let clawback_offset = 1234;
        let total_claim_time = claim_intervals.iter().sum::<u64>() + clawback_offset;

        // Create asset (XCH/CAT) & launch streaming coin
        let user_bls = sim.bls(0);
        let minter_bls = sim.bls(1000);

        let clawback_puzzle_ptr = ctx.alloc(&1)?;
        let clawback_ph = ctx.tree_hash(clawback_puzzle_ptr);
        let streaming_inner_puzzle = StreamLayer::new(
            user_bls.puzzle_hash,
            Some(clawback_ph.into()),
            total_claim_time + 1000,
            1000,
        );
        let streaming_inner_puzzle_hash: Bytes32 = streaming_inner_puzzle.puzzle_hash().into();

        let launch_hints =
            ctx.alloc(&StreamingPuzzleInfo::from_layer(streaming_inner_puzzle).get_launch_hints())?;
        let create_inner_spend = StandardLayer::new(minter_bls.pk).spend_with_conditions(
            &mut ctx,
            Conditions::new().create_coin(
                streaming_inner_puzzle_hash,
                minter_bls.coin.amount,
                Memos::Some(launch_hints),
            ),
        )?;

        let (expected_coin, expected_asset_id, expected_lp) = if xch_stream {
            ctx.spend(minter_bls.coin, create_inner_spend)?;

            (
                minter_bls
                    .coin
                    .make_child(streaming_inner_puzzle_hash, minter_bls.coin.amount),
                None,
                None,
            )
        } else {
            let (issue_cat, cats) = Cat::single_issuance(
                &mut ctx,
                minter_bls.coin.coin_id(),
                None,
                minter_bls.coin.amount,
                Conditions::new().create_coin(
                    minter_bls.puzzle_hash,
                    minter_bls.coin.amount,
                    Memos::None,
                ),
            )?;
            StandardLayer::new(minter_bls.pk).spend(&mut ctx, minter_bls.coin, issue_cat)?;
            sim.spend_coins(ctx.take(), slice::from_ref(&minter_bls.sk))?;

            let cats = Cat::spend_all(&mut ctx, &[CatSpend::new(cats[0], create_inner_spend)])?;

            (
                cats[0].coin,
                Some(cats[0].info.asset_id),
                cats[0].lineage_proof,
            )
        };

        let spends = ctx.take();
        let launch_spend = spends.last().unwrap().clone();
        benchmark.add_spends(
            &mut ctx,
            &mut sim,
            spends,
            "create",
            slice::from_ref(&minter_bls.sk),
        )?;
        sim.set_next_timestamp(1000 + claim_intervals[0])?;

        // spend streaming CAT
        let mut streamed_asset = StreamedAsset::from_parent_spend(&mut ctx, &launch_spend)?
            .0
            .unwrap();
        assert_eq!(
            streamed_asset,
            StreamedAsset {
                coin: expected_coin,
                asset_id: expected_asset_id,
                proof: expected_lp,
                info: StreamingPuzzleInfo::new(
                    user_bls.puzzle_hash,
                    Some(clawback_ph.into()),
                    total_claim_time + 1000,
                    1000,
                ),
            },
        );

        let mut claim_time = sim.next_timestamp();
        for (i, _interval) in claim_intervals.iter().enumerate() {
            /* Payment is always based on last block's timestamp */
            if i < claim_intervals.len() - 1 {
                sim.pass_time(claim_intervals[i + 1]);
            }
            sim.create_block();

            // to claim the payment, user needs to send a message to the streaming CAT
            let user_coin = sim.new_coin(user_bls.puzzle_hash, 0);
            let message_to_send: Bytes = Bytes::new(u64_to_bytes(claim_time));
            let coin_id_ptr = ctx.alloc(&streamed_asset.coin.coin_id())?;
            StandardLayer::new(user_bls.pk).spend(
                &mut ctx,
                user_coin,
                Conditions::new().send_message(23, message_to_send, vec![coin_id_ptr]),
            )?;

            streamed_asset.spend(&mut ctx, claim_time, false)?;

            let spends = ctx.take();
            let streamed_asset_spend = spends.last().unwrap().clone();
            benchmark.add_spends(
                &mut ctx,
                &mut sim,
                spends,
                "claim",
                slice::from_ref(&user_bls.sk),
            )?;

            // set up for next iteration
            if i < claim_intervals.len() - 1 {
                claim_time += claim_intervals[i + 1];
            }
            let (Some(new_streamed_asset), clawback, _) =
                StreamedAsset::from_parent_spend(&mut ctx, &streamed_asset_spend)?
            else {
                panic!("Failed to parse new streamed asset");
            };

            assert!(!clawback);
            streamed_asset = new_streamed_asset;
        }

        // Test clawback
        assert!(streamed_asset.coin.amount > 0);
        let clawback_msg_coin = sim.new_coin(clawback_ph.into(), 0);
        let claim_time = sim.next_timestamp() + 1;
        let message_to_send: Bytes = Bytes::new(u64_to_bytes(claim_time));
        let coin_id_ptr = ctx.alloc(&streamed_asset.coin.coin_id())?;
        let solution =
            ctx.alloc(&Conditions::new().send_message(23, message_to_send, vec![coin_id_ptr]))?;
        ctx.spend(clawback_msg_coin, Spend::new(clawback_puzzle_ptr, solution))?;

        streamed_asset.spend(&mut ctx, claim_time, true)?;

        let spends = ctx.take();
        let streamed_asset_spend = spends.last().unwrap().clone();
        benchmark.add_spends(
            &mut ctx,
            &mut sim,
            spends,
            "clawback",
            slice::from_ref(&user_bls.sk),
        )?;

        let (new_streamed_asset, clawback, _paid_amount_if_clawback) =
            StreamedAsset::from_parent_spend(&mut ctx, &streamed_asset_spend)?;

        assert!(clawback);
        assert!(new_streamed_asset.is_none());

        benchmark.print_summary(Some(&format!(
            "streamed-{}.costs",
            if xch_stream { "xch" } else { "cat" }
        )));

        Ok(())
    }

    #[test]
    fn test_amount_to_be_paid() -> anyhow::Result<()> {
        let info = StreamingPuzzleInfo::new(Bytes32::default(), None, 1_000_000_000, 0);

        // The intermediate product overflows u64, but the result doesn't.
        assert_eq!(info.amount_to_be_paid(u64::MAX, 500_000_000)?, u64::MAX / 2);
        assert_eq!(info.amount_to_be_paid(u64::MAX, 0)?, 0);

        // Payment times past the end are clamped, so it never pays more than the coin amount.
        assert_eq!(info.amount_to_be_paid(1000, u64::MAX)?, 1000);
        assert_eq!(info.clamp_payment_time(u64::MAX)?, 1_000_000_000);

        // Payment times before the last payment would underflow.
        let info = info.with_last_payment_time(100);
        assert!(matches!(
            info.amount_to_be_paid(1000, 99),
            Err(DriverError::InvalidStreamPaymentTime)
        ));

        // Streams that have already ended would divide by zero.
        let info = info.with_last_payment_time(1_000_000_000);
        assert!(matches!(
            info.amount_to_be_paid(1000, 1_000_000_000),
            Err(DriverError::InvalidStreamPaymentTime)
        ));

        Ok(())
    }

    #[test]
    fn test_final_payment_has_no_child() -> anyhow::Result<()> {
        let mut ctx = SpendContext::new();
        let mut sim = Simulator::new();

        let user_bls = sim.bls(0);
        let info = StreamingPuzzleInfo::new(user_bls.puzzle_hash, None, 2000, 1000);
        let coin = sim.new_coin(info.inner_puzzle_hash().into(), 1000);
        let streamed_asset = StreamedAsset::xch(coin, info);

        sim.set_next_timestamp(3000)?;
        sim.create_block();

        // The payment time is clamped to the end time, so the message has to use it as well.
        let user_coin = sim.new_coin(user_bls.puzzle_hash, 0);
        let coin_id_ptr = ctx.alloc(&coin.coin_id())?;
        StandardLayer::new(user_bls.pk).spend(
            &mut ctx,
            user_coin,
            Conditions::new().send_message(23, u64_to_bytes(2000).into(), vec![coin_id_ptr]),
        )?;

        streamed_asset.spend(&mut ctx, 3000, false)?;

        let spends = ctx.take();
        let streamed_asset_spend = spends.last().unwrap().clone();
        sim.spend_coins(spends, slice::from_ref(&user_bls.sk))?;

        // The whole amount was paid to the recipient, and the stream wasn't recreated.
        assert!(
            sim.unspent_coins(user_bls.puzzle_hash, false)
                .iter()
                .any(|coin| coin.amount == 1000)
        );
        assert!(
            sim.unspent_coins(info.inner_puzzle_hash().into(), false)
                .is_empty()
        );

        let (child, clawback, _) =
            StreamedAsset::from_parent_spend(&mut ctx, &streamed_asset_spend)?;
        assert!(child.is_none());
        assert!(!clawback);

        Ok(())
    }

    #[test]
    fn test_stream_layer_rejects_wrong_self_hash() -> anyhow::Result<()> {
        let mut ctx = SpendContext::new();

        let layer = StreamLayer::new(Bytes32::new([1; 32]), None, 2000, 1000);
        let puzzle = layer.construct_puzzle(&mut ctx)?;
        let puzzle = Puzzle::parse(&ctx, puzzle);
        assert_eq!(StreamLayer::parse_puzzle(&ctx, puzzle)?, Some(layer));

        // The remainder of each payment would be sent to the puzzle with this hash instead.
        let first_curry = ctx.curry(StreamPuzzle1stCurryArgs::new(
            layer.recipient,
            layer.clawback_ph,
            layer.end_time,
        ))?;
        let spoofed = ctx.alloc(&CurriedProgram {
            program: first_curry,
            args: StreamPuzzle2ndCurryArgs::new(Bytes32::new([2; 32]), layer.last_payment_time),
        })?;
        let spoofed = Puzzle::parse(&ctx, spoofed);
        assert_eq!(StreamLayer::parse_puzzle(&ctx, spoofed)?, None);

        // A different mod with the same curried arguments isn't a stream, which isn't an error.
        let other_first_curry = ctx.alloc(&CurriedProgram {
            program: NodePtr::NIL,
            args: StreamPuzzle1stCurryArgs::new(layer.recipient, layer.clawback_ph, layer.end_time),
        })?;
        let other_self_hash = ctx.tree_hash(other_first_curry);
        let other = ctx.alloc(&CurriedProgram {
            program: other_first_curry,
            args: StreamPuzzle2ndCurryArgs::new(other_self_hash.into(), layer.last_payment_time),
        })?;
        let other = Puzzle::parse(&ctx, other);
        assert_eq!(StreamLayer::parse_puzzle(&ctx, other)?, None);

        Ok(())
    }
}
