use chia_consensus::opcodes::{AGG_SIG_COST, AGG_SIG_ME, AGG_SIG_PARENT};
use chia_protocol::{Bytes32, CoinSpend};
use chia_sdk_types::{
    Condition, MAINNET_CONSTANTS, default_clvm_flags, is_debug_dialect_enabled, tree_hash_ptr,
};
use clvm_traits::{FromClvm, ToClvm};
use clvmr::{
    Allocator, ChiaDialect, NodePtr, dialect::Dialect, error::EvalErr, reduction::Reduction,
    run_program,
};
use rue_lir::DebugDialect;
use tracing::debug;

use crate::{
    AggSigConstants, RequiredBlsSignature, RequiredSecpSignature, SecpDialect, SignerError,
};

/// A signature that must be provided for a coin spend to be valid.
///
/// See the [crate-level documentation](crate) for an example that signs a spend.
#[derive(Debug, Clone)]
pub enum RequiredSignature {
    /// A BLS signature requested by an `AGG_SIG_*` condition, which is aggregated into the
    /// spend bundle's aggregated signature.
    Bls(RequiredBlsSignature),
    /// A secp signature checked by a `secp256k1_verify` or `secp256r1_verify` operator in the
    /// puzzle, which goes in the solution instead.
    Secp(RequiredSecpSignature),
}

impl RequiredSignature {
    /// Calculates the required signatures for a coin spend by running its puzzle with its
    /// solution.
    ///
    /// The BLS signatures come from the `AGG_SIG_*` conditions in the output, in order,
    /// followed by any secp signatures that were checked while the puzzle ran (see
    /// [`SecpDialect`](crate::SecpDialect)). Each condition is checked as described in
    /// [`RequiredBlsSignature::try_from_condition`], and conditions with the infinity public
    /// key are rejected with [`SignerError::InfinityPublicKey`].
    ///
    /// The puzzle reveal must hash to the coin's puzzle hash, otherwise
    /// [`SignerError::PuzzleHashMismatch`] is returned. This prevents a malicious
    /// spend from using a fake puzzle to request a signature that is valid for the real coin.
    ///
    /// Running the puzzle and its `AGG_SIG_*` conditions can't cost more than a block allows, otherwise
    /// [`SignerError::CostExceeded`] is returned.
    ///
    /// # Example
    ///
    /// Sign a coin whose puzzle checks a secp256k1 signature passed in as its solution:
    ///
    /// ```
    /// use chia_protocol::{Bytes, Bytes32, Coin, CoinSpend, Program};
    /// use chia_sdk_signer::{AggSigConstants, RequiredSignature, SecpPublicKey};
    /// use chia_sdk_types::{TESTNET11_CONSTANTS, run_puzzle, tree_hash_ptr};
    /// use chia_secp::K1SecretKey;
    /// use clvm_traits::{FromClvm, ToClvm, clvm_list, clvm_quote};
    /// use clvmr::Allocator;
    ///
    /// let mut allocator = Allocator::new();
    /// let secret_key = K1SecretKey::from_bytes(&[1; 32])?;
    /// let message_hash = Bytes32::new([42; 32]);
    ///
    /// // (secp256k1_verify (q . public_key) (q . message_hash) 1), where 1 is the solution
    /// let secp256k1_verify = Bytes::new(vec![0x13, 0xd6, 0x1f, 0x00]);
    /// let puzzle = clvm_list!(
    ///     secp256k1_verify,
    ///     clvm_quote!(secret_key.public_key()),
    ///     clvm_quote!(message_hash),
    ///     1
    /// )
    /// .to_clvm(&mut allocator)?;
    /// let puzzle_reveal = Program::from_clvm(&allocator, puzzle)?;
    /// let puzzle_hash = tree_hash_ptr(&allocator, puzzle).into();
    /// let coin = Coin::new(Bytes32::new([0; 32]), puzzle_hash, 1);
    ///
    /// // Use a placeholder signature in the solution while calculating what to sign.
    /// let placeholder = Bytes::new(vec![0; 64]).to_clvm(&mut allocator)?;
    /// let coin_spend = CoinSpend::new(coin, puzzle_reveal, Program::from_clvm(&allocator, placeholder)?);
    ///
    /// let constants = AggSigConstants::from(&*TESTNET11_CONSTANTS);
    /// let required = RequiredSignature::from_coin_spend(&mut allocator, &coin_spend, &constants)?;
    ///
    /// let [RequiredSignature::Secp(required)] = required.as_slice() else {
    ///     panic!("expected a single secp signature");
    /// };
    /// assert_eq!(required.public_key, SecpPublicKey::K1(secret_key.public_key()));
    ///
    /// // Sign the hash and put the signature in the solution in place of the placeholder.
    /// let signature = secret_key.sign_prehashed(&required.message_hash)?;
    /// let solution = signature.to_clvm(&mut allocator)?;
    ///
    /// // The placeholder fails the signature check, but the real signature passes.
    /// assert!(run_puzzle(&mut allocator, puzzle, placeholder).is_err());
    /// assert!(run_puzzle(&mut allocator, puzzle, solution).is_ok());
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn from_coin_spend(
        allocator: &mut Allocator,
        coin_spend: &CoinSpend,
        constants: &AggSigConstants,
    ) -> Result<Vec<Self>, SignerError> {
        let mut remaining_cost = MAINNET_CONSTANTS.max_block_cost_clvm;
        Self::from_coin_spend_with_cost(allocator, coin_spend, constants, &mut remaining_cost)
    }

    /// Calculates the required signatures like [`from_coin_spend`](Self::from_coin_spend), and subtracts the cost of
    /// doing so from `remaining_cost`.
    ///
    /// Use the same `remaining_cost` for every coin spend in a transaction, starting with the maximum CLVM cost of a
    /// block (`max_block_cost_clvm` in the consensus constants). This is what
    /// [`from_coin_spends`](Self::from_coin_spends) does, but calling this directly shows which coin spend needs each
    /// signature. Fails with [`SignerError::CostExceeded`] if there isn't enough cost left.
    ///
    /// Unlike the maximum cost of [`run_puzzle_with_cost`](chia_sdk_types::run_puzzle_with_cost), a `remaining_cost` of 0
    /// doesn't mean that there's no limit.
    ///
    /// If running the puzzle fails or there isn't enough cost left, `remaining_cost` is set to 0, since it isn't known how
    /// much was used. The transaction isn't valid in that case, so there's no need to look at its other coin spends, which
    /// fail with [`SignerError::NoCostLeft`].
    pub fn from_coin_spend_with_cost(
        allocator: &mut Allocator,
        coin_spend: &CoinSpend,
        constants: &AggSigConstants,
        remaining_cost: &mut u64,
    ) -> Result<Vec<Self>, SignerError> {
        if is_debug_dialect_enabled() {
            let dialect = DebugDialect::new(default_clvm_flags(), false);

            let result = Self::from_coin_spend_with_dialect(
                allocator,
                coin_spend,
                constants,
                &dialect,
                remaining_cost,
            );

            if result.is_err() {
                let coin_id = coin_spend.coin.coin_id();
                for item in dialect.log() {
                    debug!(%coin_id, srcloc = %item.srcloc, "{}", item.message);
                }
            }

            result
        } else {
            Self::from_coin_spend_with_dialect(
                allocator,
                coin_spend,
                constants,
                &ChiaDialect::new(default_clvm_flags()),
                remaining_cost,
            )
        }
    }

    fn from_coin_spend_with_dialect<D: Dialect>(
        allocator: &mut Allocator,
        coin_spend: &CoinSpend,
        constants: &AggSigConstants,
        dialect: &D,
        remaining_cost: &mut u64,
    ) -> Result<Vec<Self>, SignerError> {
        let puzzle = coin_spend.puzzle_reveal.to_clvm(allocator)?;

        let puzzle_hash = Bytes32::from(tree_hash_ptr(allocator, puzzle));
        if puzzle_hash != coin_spend.coin.puzzle_hash {
            return Err(SignerError::PuzzleHashMismatch {
                expected: coin_spend.coin.puzzle_hash,
                found: puzzle_hash,
            });
        }

        let solution = coin_spend.solution.to_clvm(allocator)?;
        let dialect = SecpDialect::new(dialect);

        // A maximum cost of 0 means that there's no limit, so it must not be passed to CLVM.
        if *remaining_cost == 0 {
            return Err(SignerError::NoCostLeft);
        }

        let Reduction(cost, output) =
            run_program(allocator, &dialect, puzzle, solution, *remaining_cost).map_err(
                |error| {
                    *remaining_cost = 0;
                    match error {
                        EvalErr::CostExceeded => SignerError::CostExceeded,
                        error => SignerError::Eval(error),
                    }
                },
            )?;
        charge(remaining_cost, cost)?;

        let mut result = Vec::new();

        for condition in agg_sig_conditions(allocator, output)? {
            charge(remaining_cost, AGG_SIG_COST)?;

            let Some(agg_sig) =
                Condition::<NodePtr>::from_clvm(allocator, condition)?.into_agg_sig()
            else {
                continue;
            };

            if agg_sig.public_key.is_inf() {
                return Err(SignerError::InfinityPublicKey);
            }

            result.push(Self::Bls(RequiredBlsSignature::try_from_condition(
                &coin_spend.coin,
                agg_sig,
                constants,
            )?));
        }

        for item in dialect.collect() {
            result.push(Self::Secp(item));
        }

        Ok(result)
    }

    /// Calculates the required signatures for every coin spend in a transaction, in order.
    ///
    /// Aggregating signatures for all of the [`RequiredSignature::Bls`] items gives the
    /// aggregated signature for the spend bundle. Any [`RequiredSignature::Secp`] items must
    /// be signed separately and placed in the solutions instead.
    ///
    /// See [`RequiredSignature::from_coin_spend`] for the errors that can occur. The limit on the cost is
    /// for all of the coin spends in total, since they have to fit in a block together.
    pub fn from_coin_spends(
        allocator: &mut Allocator,
        coin_spends: &[CoinSpend],
        constants: &AggSigConstants,
    ) -> Result<Vec<Self>, SignerError> {
        let mut remaining_cost = MAINNET_CONSTANTS.max_block_cost_clvm;
        let mut required_signatures = Vec::new();
        for coin_spend in coin_spends {
            required_signatures.extend(Self::from_coin_spend_with_cost(
                allocator,
                coin_spend,
                constants,
                &mut remaining_cost,
            )?);
        }
        Ok(required_signatures)
    }
}

/// Finds the `AGG_SIG_*` conditions in the output of a puzzle, without parsing them or the other conditions, whose values
/// can be large.
fn agg_sig_conditions(allocator: &Allocator, output: NodePtr) -> Result<Vec<NodePtr>, SignerError> {
    let mut conditions = Vec::<NodePtr>::from_clvm(allocator, output)?;

    conditions.retain(|&condition| {
        <(u16, NodePtr)>::from_clvm(allocator, condition)
            .is_ok_and(|(opcode, _)| (AGG_SIG_PARENT..=AGG_SIG_ME).contains(&opcode))
    });

    Ok(conditions)
}

/// Subtracts the cost from what's left, or uses it up and returns [`SignerError::CostExceeded`] if it's more than that.
fn charge(remaining_cost: &mut u64, cost: u64) -> Result<(), SignerError> {
    if let Some(remaining) = remaining_cost.checked_sub(cost) {
        *remaining_cost = remaining;
        Ok(())
    } else {
        *remaining_cost = 0;
        Err(SignerError::CostExceeded)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use chia_bls::{PublicKey, SecretKey, master_to_wallet_unhardened};
    use chia_protocol::{Bytes, Coin, Program};
    use chia_puzzle_types::DeriveSynthetic;
    use chia_sdk_types::{
        conditions::{AggSig, AggSigKind},
        consensus_flags,
    };
    use chia_secp::K1SecretKey;
    use clvm_traits::{clvm_list, clvm_quote};
    use clvm_utils::tree_hash;
    use hex_literal::hex;

    use crate::SecpPublicKey;

    const AGG_SIG_UNSAFE: u8 = 49;
    const AGG_SIG_ME: u8 = 50;
    const CREATE_COIN: u8 = 51;

    fn constants() -> AggSigConstants {
        AggSigConstants::from(&*MAINNET_CONSTANTS)
    }

    fn public_key() -> PublicKey {
        SecretKey::from_seed(&[7; 32]).public_key()
    }

    fn coin_spend(a: &Allocator, puzzle: NodePtr) -> CoinSpend {
        let puzzle_hash = tree_hash(a, puzzle).into();
        CoinSpend::new(
            Coin::new(Bytes32::from([1; 32]), puzzle_hash, 1),
            Program::from_clvm(a, puzzle).unwrap(),
            Program::default(),
        )
    }

    /// Runs the coin spend with both the debug dialect and release dialect,
    /// and checks that they agree.
    fn required(
        a: &mut Allocator,
        coin_spend: &CoinSpend,
    ) -> Result<Vec<RequiredSignature>, SignerError> {
        let mut remaining_cost = MAINNET_CONSTANTS.max_block_cost_clvm;
        let release = RequiredSignature::from_coin_spend_with_dialect(
            a,
            coin_spend,
            &constants(),
            &ChiaDialect::new(default_clvm_flags()),
            &mut remaining_cost,
        );
        let debug = RequiredSignature::from_coin_spend(a, coin_spend, &constants());
        assert_eq!(summarize(&release), summarize(&debug));
        debug
    }

    fn summarize(
        result: &Result<Vec<RequiredSignature>, SignerError>,
    ) -> Result<Vec<String>, String> {
        match result {
            Ok(required) => Ok(required
                .iter()
                .map(|item| match item {
                    RequiredSignature::Bls(bls) => {
                        format!("{:?} {}", bls.public_key, hex::encode(bls.message()))
                    }
                    RequiredSignature::Secp(secp) => {
                        format!("{:?} {}", secp.public_key, hex::encode(secp.message_hash))
                    }
                })
                .collect()),
            Err(error) => Err(error.to_string()),
        }
    }

    fn bls(required: &[RequiredSignature]) -> Vec<&RequiredBlsSignature> {
        required
            .iter()
            .filter_map(|item| match item {
                RequiredSignature::Bls(bls) => Some(bls),
                RequiredSignature::Secp(_) => None,
            })
            .collect()
    }

    fn quoted_conditions<T: ToClvm<Allocator>>(a: &mut Allocator, conditions: T) -> NodePtr {
        clvm_quote!(conditions).to_clvm(a).unwrap()
    }

    #[test]
    fn test_agg_sig_me_for_matching_puzzle() {
        let mut a = Allocator::new();
        let message = Bytes::from(vec![1, 2, 3]);
        let puzzle = quoted_conditions(
            &mut a,
            [clvm_list!(AGG_SIG_ME, public_key(), message.clone())],
        );
        let coin_spend = coin_spend(&a, puzzle);

        let required = required(&mut a, &coin_spend).unwrap();
        let bls = bls(&required);
        assert_eq!(required.len(), 1);
        assert_eq!(bls[0].public_key, public_key());
        assert_eq!(bls[0].raw_message, message);
        assert_eq!(bls[0].appended_info, coin_spend.coin.coin_id().to_vec());
        assert_eq!(bls[0].domain_string, Some(constants().me()));
    }

    #[test]
    fn test_ignores_non_agg_sig_conditions() {
        let mut a = Allocator::new();
        let puzzle = quoted_conditions(
            &mut a,
            (
                clvm_list!(CREATE_COIN, Bytes32::from([3; 32]), 1),
                (
                    clvm_list!(AGG_SIG_UNSAFE, public_key(), Bytes::from(vec![4])),
                    (),
                ),
            ),
        );
        let coin_spend = coin_spend(&a, puzzle);

        let required = required(&mut a, &coin_spend).unwrap();
        assert_eq!(required.len(), 1);
        assert_eq!(bls(&required)[0].message(), vec![4]);
    }

    #[test]
    fn test_agg_sig_conditions() {
        let mut a = Allocator::new();
        let conditions = [42, 43, 49, 50, 51, 60, 306].map(|opcode| {
            clvm_list!(opcode, public_key(), "message")
                .to_clvm(&mut a)
                .unwrap()
        });
        let atom = 50.to_clvm(&mut a).unwrap();
        let output = [conditions.to_vec(), vec![atom]]
            .concat()
            .to_clvm(&mut a)
            .unwrap();

        assert_eq!(agg_sig_conditions(&a, output).unwrap(), &conditions[1..=3]);
        assert!(agg_sig_conditions(&a, atom).is_err());
    }

    #[test]
    fn test_agg_sig_cost() {
        let mut a = Allocator::new();
        let condition = clvm_list!(AGG_SIG_ME, public_key(), "hi")
            .to_clvm(&mut a)
            .unwrap();

        // The only other cost is 20 for the quote, so 9166 signatures fit in a block. Checking all of their public
        // keys is slow, so this uses a smaller limit.
        let puzzle = quoted_conditions(&mut a, vec![condition; 10]);
        let coin_spend = coin_spend(&a, puzzle);
        let mut required = |remaining_cost: &mut u64| {
            RequiredSignature::from_coin_spend_with_cost(
                &mut a,
                &coin_spend,
                &constants(),
                remaining_cost,
            )
        };

        // The signatures are charged to the same cost as the ones of other coin spends.
        let mut remaining_cost = 20 * AGG_SIG_COST + 39;
        assert_eq!(required(&mut remaining_cost).unwrap().len(), 10);
        assert_eq!(remaining_cost, 10 * AGG_SIG_COST + 19);
        assert!(matches!(
            required(&mut remaining_cost),
            Err(SignerError::CostExceeded)
        ));

        let mut remaining_cost = 10 * AGG_SIG_COST + 20;
        assert_eq!(required(&mut remaining_cost).unwrap().len(), 10);
        assert_eq!(remaining_cost, 0);
    }

    #[test]
    fn test_no_remaining_cost() {
        let mut a = Allocator::new();

        // CLVM has no limit if the maximum cost is 0, in which case this would raise an error: (x)
        let puzzle = clvm_list!(8).to_clvm(&mut a).unwrap();
        let coin_spend = coin_spend(&a, puzzle);
        let result =
            RequiredSignature::from_coin_spend_with_cost(&mut a, &coin_spend, &constants(), &mut 0);
        assert!(matches!(result, Err(SignerError::NoCostLeft)));
    }

    #[test]
    fn test_failure_uses_up_remaining_cost() {
        let mut a = Allocator::new();

        // (x)
        let raises = clvm_list!(8).to_clvm(&mut a).unwrap();
        // (softfork (q . 100) (q . 1) (q . (sha256 (q . 1))) ()), which costs more than 100
        let softfork = clvm_list!(
            36,
            clvm_quote!(100),
            clvm_quote!(1),
            clvm_quote!(clvm_list!(11, clvm_quote!(1))),
            ()
        )
        .to_clvm(&mut a)
        .unwrap();
        let condition = clvm_list!(AGG_SIG_ME, public_key(), "hi")
            .to_clvm(&mut a)
            .unwrap();
        let signature = quoted_conditions(&mut a, vec![condition]);
        let valid = quoted_conditions(&mut a, Vec::<NodePtr>::new());
        let valid = coin_spend(&a, valid);

        for (puzzle, is_cost_error) in [(raises, false), (softfork, true), (signature, true)] {
            let coin_spend = coin_spend(&a, puzzle);
            let mut remaining_cost = AGG_SIG_COST;
            let error = RequiredSignature::from_coin_spend_with_cost(
                &mut a,
                &coin_spend,
                &constants(),
                &mut remaining_cost,
            )
            .unwrap_err();
            assert_eq!(matches!(error, SignerError::CostExceeded), is_cost_error);
            assert_eq!(matches!(error, SignerError::Eval(_)), !is_cost_error);
            assert_eq!(remaining_cost, 0);

            // The next coin spend isn't the one that failed.
            let result = RequiredSignature::from_coin_spend_with_cost(
                &mut a,
                &valid,
                &constants(),
                &mut remaining_cost,
            );
            assert!(matches!(result, Err(SignerError::NoCostLeft)));
        }
    }

    #[test]
    fn test_coin_spends_share_cost() {
        let mut a = Allocator::new();

        // An operator that consensus doesn't know, which does nothing but cost 6 billion. The last byte selects a
        // constant cost, and the ones before it are the multiplier minus 1.
        let mut args = ().to_clvm(&mut a).unwrap();
        for _ in 0..2 {
            let mut opcode = 2_999_999_999_u32.to_be_bytes().to_vec();
            opcode.push(0);
            args = clvm_list!(4, clvm_list!(Bytes::from(opcode)), args)
                .to_clvm(&mut a)
                .unwrap();
        }

        // (a (q . (q . ())) args)
        let puzzle = clvm_list!(2, clvm_quote!(clvm_quote!(())), args)
            .to_clvm(&mut a)
            .unwrap();
        let coin_spend = coin_spend(&a, puzzle);

        assert!(required(&mut a, &coin_spend).unwrap().is_empty());
        assert!(matches!(
            RequiredSignature::from_coin_spends(
                &mut a,
                &[coin_spend.clone(), coin_spend],
                &constants()
            ),
            Err(SignerError::CostExceeded)
        ));
    }

    #[test]
    fn test_rejects_fake_puzzle_reveal() {
        let mut a = Allocator::new();

        // The real coin is locked by a different puzzle
        let real_puzzle = quoted_conditions(&mut a, ());
        let real_coin = coin_spend(&a, real_puzzle).coin;

        // A fake puzzle requests an AGG_SIG_ME that would be valid for the real coin
        let fake_puzzle = quoted_conditions(
            &mut a,
            [clvm_list!(AGG_SIG_ME, public_key(), Bytes::from(vec![1]))],
        );
        let mut coin_spend = coin_spend(&a, fake_puzzle);
        let fake_puzzle_hash = coin_spend.coin.puzzle_hash;
        coin_spend.coin = real_coin;

        let result = required(&mut a, &coin_spend);
        assert!(matches!(
            result,
            Err(SignerError::PuzzleHashMismatch { expected, found })
                if expected == real_coin.puzzle_hash && found == fake_puzzle_hash
        ));
    }

    #[test]
    fn test_rejects_fake_puzzle_reveal_in_bundle() {
        let mut a = Allocator::new();
        let puzzle = quoted_conditions(
            &mut a,
            [clvm_list!(AGG_SIG_ME, public_key(), Bytes::from(vec![1]))],
        );
        let valid = coin_spend(&a, puzzle);
        let mut invalid = valid.clone();
        invalid.coin.puzzle_hash = Bytes32::from([0; 32]);

        assert_eq!(
            RequiredSignature::from_coin_spends(&mut a, std::slice::from_ref(&valid), &constants())
                .unwrap()
                .len(),
            1
        );
        assert!(matches!(
            RequiredSignature::from_coin_spends(&mut a, &[valid, invalid], &constants()),
            Err(SignerError::PuzzleHashMismatch { .. })
        ));
    }

    #[test]
    fn test_rejects_infinity_public_key() {
        let mut a = Allocator::new();
        let puzzle = quoted_conditions(
            &mut a,
            [clvm_list!(
                AGG_SIG_ME,
                PublicKey::default(),
                Bytes::from(vec![1])
            )],
        );
        let coin_spend = coin_spend(&a, puzzle);
        assert!(matches!(
            required(&mut a, &coin_spend),
            Err(SignerError::InfinityPublicKey)
        ));
    }

    #[test]
    fn test_rejects_unsafe_message_with_additional_data() {
        let mut a = Allocator::new();

        // An AGG_SIG_UNSAFE that's equivalent to an AGG_SIG_ME on another coin
        let mut message = vec![1, 2, 3];
        message.extend([5; 32]);
        message.extend(constants().me().to_bytes());

        let puzzle = quoted_conditions(
            &mut a,
            [clvm_list!(
                AGG_SIG_UNSAFE,
                public_key(),
                Bytes::from(message)
            )],
        );
        let coin_spend = coin_spend(&a, puzzle);
        assert!(matches!(
            required(&mut a, &coin_spend),
            Err(SignerError::UnsafeMessageHasAdditionalData)
        ));
    }

    #[test]
    fn test_rejects_long_message() {
        let mut a = Allocator::new();
        let puzzle = quoted_conditions(
            &mut a,
            [clvm_list!(
                AGG_SIG_ME,
                public_key(),
                Bytes::from(vec![0; 1025])
            )],
        );
        let coin_spend = coin_spend(&a, puzzle);
        assert!(matches!(
            required(&mut a, &coin_spend),
            Err(SignerError::AggSigMessageTooLong(1025))
        ));
    }

    /// `keccak256` is only available outside of the softfork guard from hard fork 2, so the
    /// message it computes isn't the one signed before then.
    #[test]
    fn test_keccak_outside_guard() {
        let mut a = Allocator::new();

        // (c (c (q . 50) (c (q . pk) (c (keccak256 (q . "abc")) ()))) ())
        let puzzle = clvm_list!(
            4,
            clvm_list!(
                4,
                clvm_quote!(AGG_SIG_ME),
                clvm_list!(
                    4,
                    clvm_quote!(public_key()),
                    clvm_list!(
                        4,
                        clvm_list!(62, clvm_quote!(Bytes::from(b"abc".to_vec()))),
                        ()
                    )
                )
            ),
            ()
        )
        .to_clvm(&mut a)
        .unwrap();
        let coin_spend = coin_spend(&a, puzzle);

        let keccak_abc = hex!("4e03657aea45a94fc7d47ba826c8d667c0d1e6e33a64a036ec44f58fa12d6c45");

        // Before hard fork 2, the operator is unknown outside the guard and returns nil.
        let required = required(&mut a, &coin_spend).unwrap();
        assert!(bls(&required)[0].raw_message.is_empty());

        let flags = consensus_flags(
            &MAINNET_CONSTANTS,
            Some(MAINNET_CONSTANTS.hard_fork2_height),
        )
        .to_clvm_flags();
        let mut remaining_cost = MAINNET_CONSTANTS.max_block_cost_clvm;
        let required = RequiredSignature::from_coin_spend_with_dialect(
            &mut a,
            &coin_spend,
            &constants(),
            &ChiaDialect::new(flags),
            &mut remaining_cost,
        )
        .unwrap();
        assert_eq!(bls(&required)[0].raw_message.as_ref(), keccak_abc);
    }

    fn secp_puzzle(a: &mut Allocator, message_hash: [u8; 32]) -> (NodePtr, SecpPublicKey) {
        let public_key = K1SecretKey::from_bytes(&[3; 32]).unwrap().public_key();
        let verify = clvm_list!(
            Bytes::from(vec![0x13, 0xd6, 0x1f, 0x00]),
            clvm_quote!(public_key),
            clvm_quote!(Bytes32::from(message_hash)),
            clvm_quote!(Bytes::from(vec![0; 64]))
        );
        // (i (secp256k1_verify ...) (q . ()) (q . ()))
        let puzzle = clvm_list!(3, verify, clvm_quote!(()), clvm_quote!(()))
            .to_clvm(a)
            .unwrap();
        (puzzle, SecpPublicKey::K1(public_key))
    }

    #[test]
    fn test_secp_signature_collected() {
        let mut a = Allocator::new();
        let (puzzle, public_key) = secp_puzzle(&mut a, [42; 32]);
        let coin_spend = coin_spend(&a, puzzle);

        let required = required(&mut a, &coin_spend).unwrap();
        assert_eq!(required.len(), 1);
        let RequiredSignature::Secp(secp) = required[0] else {
            panic!("expected a secp signature");
        };
        assert_eq!(secp.public_key, public_key);
        assert_eq!(secp.message_hash, [42; 32]);
    }

    #[test]
    fn test_secp_rejects_fake_puzzle_reveal() {
        let mut a = Allocator::new();

        // A fake puzzle can't request a secp signature over an arbitrary hash for a real coin
        let (real_puzzle, _) = secp_puzzle(&mut a, [1; 32]);
        let real_coin = coin_spend(&a, real_puzzle).coin;
        let (fake_puzzle, _) = secp_puzzle(&mut a, [2; 32]);
        let mut coin_spend = coin_spend(&a, fake_puzzle);
        coin_spend.coin = real_coin;

        assert!(matches!(
            required(&mut a, &coin_spend),
            Err(SignerError::PuzzleHashMismatch { .. })
        ));
    }

    #[test]
    fn test_messages() {
        let coin = Coin::new(Bytes32::from([1; 32]), Bytes32::from([2; 32]), 3);

        let root_sk = SecretKey::from_bytes(&hex!(
            "1b72f8ed55860ea5441729c8e36ce1d6f4c8be9bbcf658502a7a0169f55638b9"
        ))
        .unwrap();
        let public_key = master_to_wallet_unhardened(&root_sk.public_key(), 0).derive_synthetic();

        let message: Bytes = vec![1, 2, 3].into();

        macro_rules! condition {
            ($variant:ident) => {
                AggSig {
                    kind: AggSigKind::$variant,
                    public_key: public_key.clone(),
                    message: message.clone(),
                }
            };
        }

        let cases = vec![
            (
                condition!(Me),
                hex::encode(coin.coin_id()),
                Some(hex::encode(MAINNET_CONSTANTS.agg_sig_me_additional_data)),
            ),
            (condition!(Unsafe), String::new(), None),
            (
                condition!(Parent),
                "0101010101010101010101010101010101010101010101010101010101010101".to_string(),
                Some(
                    "baf5d69c647c91966170302d18521b0a85663433d161e72c826ed08677b53a74".to_string(),
                ),
            ),
            (
                condition!(Puzzle),
                "0202020202020202020202020202020202020202020202020202020202020202".to_string(),
                Some(
                    "284fa2ef486c7a41cc29fc99c9d08376161e93dd37817edb8219f42dca7592c4".to_string(),
                ),
            ),
            (
                condition!(ParentPuzzle),
                "0101010101010101010101010101010101010101010101010101010101010101\
0202020202020202020202020202020202020202020202020202020202020202"
                    .to_string(),
                Some(
                    "2ebfdae17b29d83bae476a25ea06f0c4bd57298faddbbc3ec5ad29b9b86ce5df".to_string(),
                ),
            ),
            (
                condition!(Amount),
                "03".to_string(),
                Some(
                    "cda186a9cd030f7a130fae45005e81cae7a90e0fa205b75f6aebc0d598e0348e".to_string(),
                ),
            ),
            (
                condition!(PuzzleAmount),
                "020202020202020202020202020202020202020202020202020202020202020203".to_string(),
                Some(
                    "0f7d90dff0613e6901e24dae59f1e690f18b8f5fbdcf1bb192ac9deaf7de22ad".to_string(),
                ),
            ),
            (
                condition!(ParentAmount),
                "010101010101010101010101010101010101010101010101010101010101010103".to_string(),
                Some(
                    "585796bd90bb553c0430b87027ffee08d88aba0162c6e1abbbcc6b583f2ae7f9".to_string(),
                ),
            ),
        ];

        let constants = AggSigConstants::from(&*MAINNET_CONSTANTS);

        for (condition, appended_info, domain_string) in cases {
            let required = RequiredBlsSignature::from_condition(&coin, condition, &constants);

            assert_eq!(required.public_key, public_key);
            assert_eq!(required.raw_message, message);
            assert_eq!(hex::encode(&required.appended_info), appended_info);
            assert_eq!(required.domain_string.map(hex::encode), domain_string);

            let mut message = Vec::<u8>::new();
            message.extend(required.raw_message.as_ref());
            message.extend(&required.appended_info);
            if let Some(domain_string) = required.domain_string {
                message.extend(domain_string.to_bytes());
            }

            assert_eq!(hex::encode(message), hex::encode(required.message()));
        }
    }
}
