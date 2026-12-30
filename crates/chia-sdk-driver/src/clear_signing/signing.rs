use chia_consensus::opcodes::{
    CREATE_COIN_ANNOUNCEMENT, CREATE_PUZZLE_ANNOUNCEMENT, RECEIVE_MESSAGE, SEND_MESSAGE,
};
use chia_protocol::{Bytes, Bytes32};
use chia_sdk_types::{
    Mod,
    puzzles::{
        AddDelegatedPuzzleWrapper, Force1of2RestrictedVariable, ForceSingletonRecreationMod,
        PreventConditionOpcode, PreventMultipleCreateCoinsMod, Timelock,
    },
};
use clvm_utils::{ToTreeHash, TreeHash};

/// The message that a vault custody member which commits to the vault's puzzle hash signs, which is the delegated
/// puzzle hash followed by the vault coin's full puzzle hash.
///
/// This is the full `AGG_SIG_PUZZLE` message of a [`BlsMemberPuzzleAssert`](chia_sdk_types::puzzles::BlsMemberPuzzleAssert).
/// The secp256k1 and secp256r1 puzzle assert members sign the SHA-256 hash of it instead. Since it doesn't commit to
/// the coin id, the signature can be replayed on any vault coin with the same puzzle hash.
pub fn calculate_vault_puzzle_message(
    delegated_puzzle_hash: Bytes32,
    vault_puzzle_hash: Bytes32,
) -> Bytes {
    [
        delegated_puzzle_hash.to_bytes(),
        vault_puzzle_hash.to_bytes(),
    ]
    .concat()
    .into()
}

/// The message that a vault custody member which commits to the vault's coin id signs, which is the delegated puzzle
/// hash followed by the vault coin id and the network's genesis challenge.
///
/// This is the full `AGG_SIG_ME` message of a [`BlsMember`](chia_sdk_types::puzzles::BlsMember), whose additional
/// data is the genesis challenge. The secp256k1 and secp256r1 members sign the SHA-256 hash of the delegated puzzle
/// hash and coin id instead, without the genesis challenge.
pub fn calculate_vault_coin_message(
    delegated_puzzle_hash: Bytes32,
    vault_coin_id: Bytes32,
    genesis_challenge: Bytes32,
) -> Bytes {
    [
        delegated_puzzle_hash.to_bytes(),
        vault_coin_id.to_bytes(),
        genesis_challenge.to_bytes(),
    ]
    .concat()
    .into()
}

/// The version of a vault's puzzle, which determines the restrictions on its recovery path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum VaultVersion {
    /// The original vault format.
    Legacy,
    /// Adds a [`ForceSingletonRecreationMod`] wrapper to the end of the recovery path's restrictions, so that
    /// starting recovery must recreate the vault singleton rather than melting it or changing its amount.
    ForceSingletonRecreation,
}

/// Calculates the delegated puzzle hash that a recovery key signs when starting recovery, which is the
/// delegated puzzle hash wrapped in each of the recovery path's delegated puzzle wrappers.
///
/// This can be passed to [`calculate_vault_coin_message`] or [`calculate_vault_puzzle_message`], depending
/// on which message format the recovery key signs.
pub fn vault_recovery_delegated_puzzle_hash(
    delegated_puzzle_hash: Bytes32,
    left_side_subtree_hash: Bytes32,
    recovery_timelock: u64,
    version: VaultVersion,
) -> Bytes32 {
    let mut delegated_puzzle_hash: TreeHash = delegated_puzzle_hash.into();

    let mut restrictions = vec![
        Force1of2RestrictedVariable::new(
            left_side_subtree_hash,
            0,
            vec![Timelock::new(recovery_timelock).curry_tree_hash()]
                .tree_hash()
                .into(),
            ().tree_hash().into(),
        )
        .curry_tree_hash(),
        PreventConditionOpcode::new(CREATE_COIN_ANNOUNCEMENT).curry_tree_hash(),
        PreventConditionOpcode::new(CREATE_PUZZLE_ANNOUNCEMENT).curry_tree_hash(),
        PreventConditionOpcode::new(SEND_MESSAGE).curry_tree_hash(),
        PreventConditionOpcode::new(RECEIVE_MESSAGE).curry_tree_hash(),
        PreventMultipleCreateCoinsMod::mod_hash(),
    ];

    match version {
        VaultVersion::Legacy => {}
        VaultVersion::ForceSingletonRecreation => {
            restrictions.push(ForceSingletonRecreationMod::mod_hash());
        }
    }

    for restriction in restrictions.into_iter().rev() {
        delegated_puzzle_hash =
            AddDelegatedPuzzleWrapper::new(restriction, delegated_puzzle_hash).curry_tree_hash();
    }

    delegated_puzzle_hash.into()
}

/// The message that a recovery key signs to start recovery of a vault, if it signs the
/// [`calculate_vault_coin_message`] format. This is the coin message of the
/// [`vault_recovery_delegated_puzzle_hash`].
///
/// `left_side_subtree_hash` is the hash of the left side of the vault's 1-of-2 custody, which recovery must keep.
/// The new custody can only change the right side, which is restricted by the `recovery_timelock`.
pub fn calculate_vault_start_recovery_message(
    delegated_puzzle_hash: Bytes32,
    left_side_subtree_hash: Bytes32,
    recovery_timelock: u64,
    vault_coin_id: Bytes32,
    genesis_challenge: Bytes32,
    version: VaultVersion,
) -> Bytes {
    calculate_vault_coin_message(
        vault_recovery_delegated_puzzle_hash(
            delegated_puzzle_hash,
            left_side_subtree_hash,
            recovery_timelock,
            version,
        ),
        vault_coin_id,
        genesis_challenge,
    )
}

/// Checks a Legacy recovery start against the exact BLS coin message being requested.
/// Returns the mojos lost by the singleton **at completion** (the original finish recreates
/// one mojo). The start itself preserves all value. This difference is neither a reserved
/// fee nor a guarantee about the total fee of a future bundle.
///
/// Supply the current coin and vault from trusted state, the expected recovery restrictions,
/// and the **recovering** custody hash independently built from the intended target, wait
/// and one-mojo finish. Never take the expected hash from the quoted output. The caller must
/// check the recovery key and use only the verified message. This checks the inner quote
/// and its wrapped signing commitment, not a signature, lineage, or a future finish spend.
/// Puzzle-only and controller authorizations are unsupported.
#[allow(clippy::too_many_arguments)]
pub fn verify_legacy_vault_recovery_start(
    allocator: &clvmr::Allocator,
    quoted: clvmr::NodePtr,
    vault: crate::VaultInfo,
    coin: chia_protocol::Coin,
    expected_recovering_hash: Bytes32,
    recovery: crate::ControlledVaultRecovery,
    coin_message: &[u8],
    genesis_challenge: Bytes32,
) -> Result<u64, crate::DriverError> {
    use crate::{
        CLEAR_SIGNING_DEFAULT_MAX_COST, CostBudget, DriverError, SingletonInfo, Spend, VAULT_AMOUNT,
    };
    use chia_sdk_types::{Condition, tree_hash_ptr};

    if coin.puzzle_hash != vault.puzzle_hash().into() {
        return Err(DriverError::WrongSigningVaultPuzzleHash);
    }
    if recovery.version != VaultVersion::Legacy
        || coin.amount.is_multiple_of(2)
        || expected_recovering_hash == vault.custody_hash.into()
    {
        return Err(DriverError::InvalidLegacyRecoveryStart);
    }

    let mut budget = CostBudget::new(CLEAR_SIGNING_DEFAULT_MAX_COST);
    budget.charge_tree(allocator, quoted)?;
    let conditions = super::delegated_spend::parse_delegated_spend_with_budget(
        allocator,
        Spend::new(quoted, clvmr::NodePtr::NIL),
        &mut budget,
    )?;
    let coin_id = coin.coin_id();
    let mut recreated = false;
    for condition in conditions {
        match condition {
            Condition::CreateCoin(output)
                if !recreated
                    && output.puzzle_hash == expected_recovering_hash
                    && output.amount == coin.amount =>
            {
                recreated = true;
            }
            Condition::AssertMyAmount(assertion) if assertion.amount == coin.amount => {}
            Condition::AssertMyCoinId(assertion) if assertion.coin_id == coin_id => {}
            Condition::AssertBeforeSecondsAbsolute(_) => {}
            _ => return Err(DriverError::InvalidLegacyRecoveryStart),
        }
    }

    if !recreated
        || coin_message
            != calculate_vault_start_recovery_message(
                tree_hash_ptr(allocator, quoted).into(),
                recovery.left_side_subtree_hash,
                recovery.recovery_timelock,
                coin_id,
                genesis_challenge,
                recovery.version,
            )
            .as_ref()
    {
        return Err(DriverError::InvalidLegacyRecoveryStart);
    }
    Ok(coin.amount - VAULT_AMOUNT)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_force_singleton_recreation_is_innermost_recovery_wrapper() {
        let delegated_puzzle_hash = Bytes32::new([1; 32]);
        let left_side_subtree_hash = Bytes32::new([2; 32]);

        let legacy = vault_recovery_delegated_puzzle_hash(
            delegated_puzzle_hash,
            left_side_subtree_hash,
            100,
            VaultVersion::Legacy,
        );

        let force_singleton_recreation = vault_recovery_delegated_puzzle_hash(
            delegated_puzzle_hash,
            left_side_subtree_hash,
            100,
            VaultVersion::ForceSingletonRecreation,
        );

        assert_ne!(legacy, force_singleton_recreation);

        let wrapped = AddDelegatedPuzzleWrapper::new(
            ForceSingletonRecreationMod::mod_hash(),
            TreeHash::from(delegated_puzzle_hash),
        )
        .curry_tree_hash();

        assert_eq!(
            force_singleton_recreation,
            vault_recovery_delegated_puzzle_hash(
                wrapped.into(),
                left_side_subtree_hash,
                100,
                VaultVersion::Legacy,
            )
        );
    }

    #[test]
    fn test_start_recovery_message_format() {
        let delegated_puzzle_hash = Bytes32::new([1; 32]);
        let left_side_subtree_hash = Bytes32::new([2; 32]);
        let vault_coin_id = Bytes32::new([3; 32]);
        let genesis_challenge = Bytes32::new([4; 32]);

        for version in [VaultVersion::Legacy, VaultVersion::ForceSingletonRecreation] {
            let wrapped = vault_recovery_delegated_puzzle_hash(
                delegated_puzzle_hash,
                left_side_subtree_hash,
                100,
                version,
            );

            assert_eq!(
                calculate_vault_start_recovery_message(
                    delegated_puzzle_hash,
                    left_side_subtree_hash,
                    100,
                    vault_coin_id,
                    genesis_challenge,
                    version,
                ),
                Bytes::from(
                    [
                        wrapped.to_vec(),
                        vault_coin_id.to_vec(),
                        genesis_challenge.to_vec()
                    ]
                    .concat()
                )
            );
        }
    }
}

#[cfg(test)]
mod legacy_tests {
    use super::*;
    use crate::{
        ControlledVaultRecovery, Reveals, SingletonInfo, SpendContext, VaultInfo,
        parse_vault_transaction,
    };
    use chia_protocol::Coin;
    use chia_puzzle_types::Memos;
    use chia_sdk_types::Conditions;

    #[test]
    fn legacy_recovery_start() -> anyhow::Result<()> {
        let mut ctx = SpendContext::new();
        let info = VaultInfo::new([1; 32].into(), [2; 32].into());
        let target = Bytes32::from([3; 32]);
        let genesis = Bytes32::from([4; 32]);
        let recovery = ControlledVaultRecovery::new([5; 32].into(), 100, VaultVersion::Legacy);
        for amount in [0, 1, 2, 3, 7, u64::MAX] {
            let coin = Coin::new([6; 32].into(), info.puzzle_hash().into(), amount);
            let conditions = Conditions::new()
                .create_coin(target, amount, Memos::None)
                .assert_my_amount(amount)
                .assert_before_seconds_absolute(1000);
            let spend = ctx.delegated_spend(conditions.clone())?;
            let mut reveals = Reveals::default();
            reveals.reveal_signing_vault(info.custody_hash.into(), Some(coin));
            assert_eq!(
                parse_vault_transaction(reveals, &mut ctx, info.launcher_id, spend).is_ok(),
                amount == 1
            );
            let message = |ctx: &SpendContext, spend: crate::Spend| {
                calculate_vault_start_recovery_message(
                    ctx.tree_hash(spend.puzzle).into(),
                    recovery.left_side_subtree_hash,
                    recovery.recovery_timelock,
                    coin.coin_id(),
                    genesis,
                    recovery.version,
                )
            };
            let verify = |ctx: &SpendContext, spend: crate::Spend, coin, target, msg: Bytes| {
                verify_legacy_vault_recovery_start(
                    ctx,
                    spend.puzzle,
                    info,
                    coin,
                    target,
                    recovery,
                    &msg,
                    genesis,
                )
            };
            let msg = message(&ctx, spend);
            let result = verify(&ctx, spend, coin, target, msg.clone());
            if amount % 2 == 0 {
                assert!(result.is_err());
                continue;
            }
            assert_eq!(result?, amount - 1);
            assert!(verify(&ctx, spend, coin, target, Bytes::default()).is_err());
            assert!(verify(&ctx, spend, coin, genesis, msg.clone()).is_err());
            assert!(
                verify(
                    &ctx,
                    spend,
                    Coin::new(genesis, coin.puzzle_hash, amount),
                    target,
                    msg.clone()
                )
                .is_err()
            );
            assert!(matches!(
                verify(&ctx, spend, Coin::new(genesis, target, amount), target, msg),
                Err(crate::DriverError::WrongSigningVaultPuzzleHash)
            ));
            let hash = ctx.tree_hash(spend.puzzle).into();
            let wrapped = vault_recovery_delegated_puzzle_hash(
                hash,
                recovery.left_side_subtree_hash,
                recovery.recovery_timelock,
                recovery.version,
            );
            for wrong in [
                calculate_vault_puzzle_message(wrapped, coin.puzzle_hash),
                calculate_vault_coin_message(hash, coin.coin_id(), genesis),
                calculate_vault_coin_message(wrapped, coin.coin_id(), target),
            ] {
                assert!(verify(&ctx, spend, coin, target, wrong).is_err());
            }
            let newer = VaultVersion::ForceSingletonRecreation;
            let newer_message = calculate_vault_start_recovery_message(
                hash,
                recovery.left_side_subtree_hash,
                recovery.recovery_timelock,
                coin.coin_id(),
                genesis,
                newer,
            );
            assert!(
                verify_legacy_vault_recovery_start(
                    &ctx,
                    spend.puzzle,
                    info,
                    coin,
                    target,
                    ControlledVaultRecovery {
                        version: newer,
                        ..recovery
                    },
                    &newer_message,
                    genesis,
                )
                .is_err()
            );
            for invalid in [
                Conditions::new()
                    .create_coin(target, amount ^ 2, Memos::None)
                    .assert_before_seconds_absolute(1000),
                Conditions::new().assert_before_seconds_absolute(1000),
                conditions.clone().assert_my_coin_id(genesis),
                conditions.clone().assert_my_amount(amount ^ 2),
                conditions.clone().create_coin(target, 2, Memos::None),
                conditions.reserve_fee(2),
            ] {
                let bad = ctx.delegated_spend(invalid)?;
                assert!(verify(&ctx, bad, coin, target, message(&ctx, bad)).is_err());
            }
        }
        Ok(())
    }
}
