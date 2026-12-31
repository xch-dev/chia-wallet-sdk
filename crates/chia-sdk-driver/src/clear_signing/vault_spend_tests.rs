//! Clear signing of how the top-level vault itself is spent: the addresses it receives at, the messages its custody
//! members sign, and the recovery paths that finish or cancel a recovery. Also, the reveals that clear signing must
//! reject.

use anyhow::Result;
use chia_bls::{Signature, sign};
use chia_consensus::validation_error::ErrorCode;
use chia_protocol::{Bytes, Bytes32, Coin, CoinSpend, Program, SpendBundle};
use chia_puzzle_types::{
    Memos,
    offer::{NotarizedPayment, Payment, SettlementPaymentsSolution},
    singleton::SingletonArgs,
};
use chia_puzzles::{SETTLEMENT_PAYMENT, SETTLEMENT_PAYMENT_HASH};
use chia_sdk_test::{BlsPair, K1Pair, R1Pair, Simulator, SimulatorError};
use chia_sdk_types::{
    Conditions, Mod, announcement_id,
    puzzles::{
        BlsMember, K1Member, K1MemberPuzzleAssert, K1MemberPuzzleAssertSolution, K1MemberSolution,
        PasskeyMember, PasskeyMemberPuzzleAssert, PasskeyMemberPuzzleAssertSolution,
        PasskeyMemberSolution, R1Member, R1MemberPuzzleAssert, R1MemberPuzzleAssertSolution,
        R1MemberSolution, Timelock,
    },
    tree_hash_notarized_payment,
};
use chia_sha2::Sha256;
use clvm_utils::{ToTreeHash, TreeHash};
use clvmr::NodePtr;
use rstest::rstest;

use crate::{
    Action, ClearSigningAsset, CustodyInfo, DriverError, Id, InnerPuzzleSpend, Launcher, MipsSpend,
    MofN, P2Singleton, Restriction, RestrictionKind, Reveals, Spend, SpendContext, StandardLayer,
    TestP2Puzzle, TestVault, TransferType, Vault, VaultOutput, VaultTransaction,
    calculate_vault_coin_message, calculate_vault_puzzle_message, mips_puzzle_hash,
    parse_vault_transaction,
};

fn mint_vault(
    sim: &mut Simulator,
    ctx: &mut SpendContext,
    custody_hash: TreeHash,
) -> Result<Vault> {
    let alice = sim.bls(1);
    let (conditions, vault) =
        Launcher::new(alice.coin.coin_id(), 1).mint_vault(ctx, custody_hash, ())?;
    StandardLayer::new(alice.pk).spend(ctx, alice.coin, conditions)?;
    sim.spend_coins(ctx.take(), &[alice.sk])?;
    Ok(vault)
}

/// Clear signs a spend of the vault that only recreates it (or melts it), with its custody hash and coin revealed, as
/// a signer would before it signs.
fn parse_signing_vault(
    ctx: &mut SpendContext,
    vault: &Vault,
    delegated_spend: Spend,
) -> Result<VaultTransaction> {
    let mut reveals = Reveals::default();
    reveals.reveal_signing_vault(vault.info.custody_hash.into(), Some(vault.coin));
    Ok(parse_vault_transaction(
        reveals,
        ctx,
        vault.info.launcher_id,
        delegated_spend,
    )?)
}

fn sha256(message: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(message);
    hasher.finalize()
}

/// Unpadded `base64url`, which is how `WebAuthn` encodes the challenge in the client data JSON.
fn base64_url(bytes: &[u8]) -> String {
    const CHARSET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

    let mut output = String::new();

    for chunk in bytes.chunks(3) {
        let mut buffer = [0; 3];
        buffer[..chunk.len()].copy_from_slice(chunk);
        let value = u32::from(buffer[0]) << 16 | u32::from(buffer[1]) << 8 | u32::from(buffer[2]);

        for i in 0..=chunk.len() {
            output.push(CHARSET[(value >> (18 - i * 6)) as usize & 63] as char);
        }
    }

    output
}

/// A passkey's response to a `WebAuthn` request whose challenge is the digest, which is what it signs.
struct PasskeyResponse {
    authenticator_data: Bytes,
    client_data_json: Bytes,
    challenge_index: usize,
    signed_hash: [u8; 32],
}

impl PasskeyResponse {
    fn new(digest: [u8; 32]) -> Self {
        let challenge = base64_url(&digest);
        let client_data_json = format!(
            r#"{{"type":"webauthn.get","challenge":"{challenge}","origin":"https://vault.example.com","crossOrigin":false}}"#
        );
        let challenge_index = client_data_json.find(r#""challenge":"#).unwrap();
        let authenticator_data = Bytes::new([0x49; 37].to_vec());

        let mut hasher = Sha256::new();
        hasher.update(&authenticator_data);
        hasher.update(sha256(client_data_json.as_bytes()));

        Self {
            authenticator_data,
            client_data_json: client_data_json.into_bytes().into(),
            challenge_index,
            signed_hash: hasher.finalize(),
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum SecpMember {
    K1,
    R1,
    Passkey,
    K1PuzzleAssert,
    R1PuzzleAssert,
    PasskeyPuzzleAssert,
}

impl SecpMember {
    fn signs_puzzle_hash(self) -> bool {
        matches!(
            self,
            Self::K1PuzzleAssert | Self::R1PuzzleAssert | Self::PasskeyPuzzleAssert
        )
    }

    fn puzzle_hash(self, k1: &K1Pair, r1: &R1Pair) -> TreeHash {
        match self {
            Self::K1 => K1Member::new(k1.pk).curry_tree_hash(),
            Self::R1 => R1Member::new(r1.pk).curry_tree_hash(),
            Self::Passkey => PasskeyMember::new(r1.pk).curry_tree_hash(),
            Self::K1PuzzleAssert => K1MemberPuzzleAssert::new(k1.pk).curry_tree_hash(),
            Self::R1PuzzleAssert => R1MemberPuzzleAssert::new(r1.pk).curry_tree_hash(),
            Self::PasskeyPuzzleAssert => PasskeyMemberPuzzleAssert::new(r1.pk).curry_tree_hash(),
        }
    }

    /// The member's spend, signing the digest for the vault coin.
    fn spend(
        self,
        ctx: &mut SpendContext,
        k1: &K1Pair,
        r1: &R1Pair,
        coin: Coin,
        digest: [u8; 32],
    ) -> Result<Spend> {
        let coin_id = coin.coin_id();
        let puzzle_hash = coin.puzzle_hash;

        let (puzzle, solution) = match self {
            Self::K1 => (
                ctx.curry(K1Member::new(k1.pk))?,
                ctx.alloc(&K1MemberSolution::new(
                    coin_id,
                    k1.sk.sign_prehashed(&digest)?,
                ))?,
            ),
            Self::R1 => (
                ctx.curry(R1Member::new(r1.pk))?,
                ctx.alloc(&R1MemberSolution::new(
                    coin_id,
                    r1.sk.sign_prehashed(&digest)?,
                ))?,
            ),
            Self::K1PuzzleAssert => (
                ctx.curry(K1MemberPuzzleAssert::new(k1.pk))?,
                ctx.alloc(&K1MemberPuzzleAssertSolution::new(
                    puzzle_hash,
                    k1.sk.sign_prehashed(&digest)?,
                ))?,
            ),
            Self::R1PuzzleAssert => (
                ctx.curry(R1MemberPuzzleAssert::new(r1.pk))?,
                ctx.alloc(&R1MemberPuzzleAssertSolution::new(
                    puzzle_hash,
                    r1.sk.sign_prehashed(&digest)?,
                ))?,
            ),
            Self::Passkey => {
                let response = PasskeyResponse::new(digest);
                (
                    ctx.curry(PasskeyMember::new(r1.pk))?,
                    ctx.alloc(&PasskeyMemberSolution {
                        authenticator_data: response.authenticator_data,
                        client_data_json: response.client_data_json,
                        challenge_index: response.challenge_index,
                        signature: r1.sk.sign_prehashed(&response.signed_hash)?,
                        coin_id,
                    })?,
                )
            }
            Self::PasskeyPuzzleAssert => {
                let response = PasskeyResponse::new(digest);
                (
                    ctx.curry(PasskeyMemberPuzzleAssert::new(r1.pk))?,
                    ctx.alloc(&PasskeyMemberPuzzleAssertSolution {
                        authenticator_data: response.authenticator_data,
                        client_data_json: response.client_data_json,
                        challenge_index: response.challenge_index,
                        signature: r1.sk.sign_prehashed(&response.signed_hash)?,
                        puzzle_hash,
                    })?,
                )
            }
        };

        Ok(Spend::new(puzzle, solution))
    }
}

/// Spends a vault whose custody is a single secp member, signing the digest. Returns whether the spend is valid.
fn spend_secp_vault(
    sim: &mut Simulator,
    ctx: &mut SpendContext,
    vault: &Vault,
    member: SecpMember,
    keys: (&K1Pair, &R1Pair),
    delegated_spend: Spend,
    digest: [u8; 32],
) -> Result<bool> {
    let member_spend = member.spend(ctx, keys.0, keys.1, vault.coin, digest)?;

    let mut spend = MipsSpend::new(delegated_spend);
    spend.members.insert(
        vault.info.custody_hash,
        InnerPuzzleSpend::new(0, vec![], member_spend),
    );
    vault.spend(ctx, &spend)?;

    // There are no BLS signatures, so the spend is validated directly rather than signed first.
    match sim.new_transaction(SpendBundle::new(ctx.take(), Signature::default())) {
        Ok(_) => Ok(true),
        Err(SimulatorError::Validation(_)) => Ok(false),
        Err(error) => Err(error.into()),
    }
}

/// The secp256k1, secp256r1 and passkey members sign the SHA-256 hash of the message that clear signing gives the
/// signer, rather than the message itself. A coin member's message is the delegated puzzle hash and the coin id, without
/// the genesis challenge that a BLS member's `AGG_SIG_ME` adds. A passkey signs it as the `WebAuthn` challenge.
#[rstest]
fn test_clear_signing_secp_signing_messages(
    #[values(
        SecpMember::K1,
        SecpMember::R1,
        SecpMember::Passkey,
        SecpMember::K1PuzzleAssert,
        SecpMember::R1PuzzleAssert,
        SecpMember::PasskeyPuzzleAssert
    )]
    member: SecpMember,
) -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let k1 = K1Pair::new(1);
    let r1 = R1Pair::new(1);

    let custody_hash = mips_puzzle_hash(0, vec![], member.puzzle_hash(&k1, &r1), true);
    let vault = mint_vault(&mut sim, &mut ctx, custody_hash)?;

    let delegated_spend =
        ctx.delegated_spend(Conditions::new().create_coin(custody_hash.into(), 1, Memos::None))?;

    let tx = parse_signing_vault(&mut ctx, &vault, delegated_spend)?;
    assert_eq!(
        tx.vault_child,
        Some(VaultOutput::new(custody_hash.into(), 1))
    );

    // The message is calculated from what clear signing returns, rather than from the request.
    let signing_vault = tx.signing_vault.expect("the signing vault is revealed");
    assert_eq!(signing_vault.puzzle_hash, vault.coin.puzzle_hash);
    assert_eq!(signing_vault.coin, Some(vault.coin));

    let genesis_challenge = sim.constants().genesis_challenge;

    let (digest, wrong_digest) = if member.signs_puzzle_hash() {
        let message =
            calculate_vault_puzzle_message(tx.delegated_puzzle_hash, signing_vault.puzzle_hash);
        assert_eq!(
            message,
            Bytes::from(
                [
                    tx.delegated_puzzle_hash.to_vec(),
                    vault.coin.puzzle_hash.to_vec()
                ]
                .concat()
            )
        );

        // A puzzle assert member doesn't accept a signature of the coin message instead.
        let coin_message = [
            tx.delegated_puzzle_hash.to_vec(),
            vault.coin.coin_id().to_vec(),
        ]
        .concat();
        (sha256(&message), sha256(&coin_message))
    } else {
        let coin_id = signing_vault.coin.unwrap().coin_id();
        let message =
            calculate_vault_coin_message(tx.delegated_puzzle_hash, coin_id, genesis_challenge);

        // The secp members don't include the genesis challenge, so they sign the hash of the BLS message without it.
        let (without_genesis, genesis) = message.split_at(64);
        assert_eq!(genesis, genesis_challenge.as_ref());
        assert_eq!(
            without_genesis,
            [tx.delegated_puzzle_hash.to_vec(), coin_id.to_vec()].concat()
        );

        (sha256(without_genesis), sha256(&message))
    };

    // The wrong digest is rejected, and the vault is still unspent.
    assert!(!spend_secp_vault(
        &mut sim,
        &mut ctx,
        &vault,
        member,
        (&k1, &r1),
        delegated_spend,
        wrong_digest,
    )?);

    assert!(spend_secp_vault(
        &mut sim,
        &mut ctx,
        &vault,
        member,
        (&k1, &r1),
        delegated_spend,
        digest,
    )?);

    Ok(())
}

/// A vault in the middle of a recovery, in the shape that Cloud Wallet uses (see `primitives/mips/memo/vault_tests.rs`).
/// It's a 1 of 2 between the custody keys, which can cancel the recovery, and a member that's the quoted conditions
/// that finish it, behind a timelock restriction. Anyone can spend that member once the timelock has passed, since
/// it doesn't check the delegated puzzle.
struct RecoveringVault {
    custody_key: BlsPair,
    custody_member_hash: TreeHash,
    finish_member_hash: TreeHash,
    finish_puzzle: NodePtr,
    timelock: u64,
    /// The custody hash of the vault while it's being recovered.
    custody_hash: TreeHash,
    /// The custody hash of the vault before recovery started, which cancelling the recovery returns it to.
    original_custody_hash: Bytes32,
    /// The custody hash that finishing the recovery changes the vault to.
    recovered_custody_hash: Bytes32,
}

impl RecoveringVault {
    fn new(ctx: &mut SpendContext, force_singleton_recreation: bool) -> Result<Self> {
        let custody_key = BlsPair::new(1);
        let recovery_key = BlsPair::new(2);
        let new_custody_key = BlsPair::new(3);
        let timelock = 100;

        let custody_member_hash = mips_puzzle_hash(
            0,
            vec![],
            BlsMember::new(custody_key.pk).curry_tree_hash(),
            false,
        );

        // The recovery key's own path isn't spent here, so its restrictions are left out of the original custody.
        let recovery_member_hash = mips_puzzle_hash(
            0,
            vec![],
            BlsMember::new(recovery_key.pk).curry_tree_hash(),
            false,
        );
        let original_custody_hash = mips_puzzle_hash(
            0,
            vec![],
            MofN::new(1, vec![custody_member_hash, recovery_member_hash]).inner_puzzle_hash(),
            true,
        );

        let new_custody_member_hash = mips_puzzle_hash(
            0,
            vec![],
            BlsMember::new(new_custody_key.pk).curry_tree_hash(),
            false,
        );
        let recovered_custody_hash = mips_puzzle_hash(
            0,
            vec![],
            MofN::new(1, vec![new_custody_member_hash, recovery_member_hash]).inner_puzzle_hash(),
            true,
        );

        let mut finish_conditions = Conditions::new()
            .create_coin(recovered_custody_hash.into(), 1, Memos::None)
            .assert_seconds_relative(timelock);
        if force_singleton_recreation {
            finish_conditions = finish_conditions.assert_my_amount(1);
        }
        let finish_puzzle = ctx.delegated_spend(finish_conditions)?.puzzle;
        let finish_member_hash = mips_puzzle_hash(
            0,
            vec![Self::timelock_restriction(timelock)],
            ctx.tree_hash(finish_puzzle),
            false,
        );

        let custody_hash = mips_puzzle_hash(
            0,
            vec![],
            MofN::new(1, vec![custody_member_hash, finish_member_hash]).inner_puzzle_hash(),
            true,
        );

        Ok(Self {
            custody_key,
            custody_member_hash,
            finish_member_hash,
            finish_puzzle,
            timelock,
            custody_hash,
            original_custody_hash: original_custody_hash.into(),
            recovered_custody_hash: recovered_custody_hash.into(),
        })
    }

    fn timelock_restriction(timelock: u64) -> Restriction {
        Restriction {
            kind: RestrictionKind::MemberCondition,
            puzzle_hash: Timelock::new(timelock).curry_tree_hash(),
        }
    }

    fn top_level_spend(&self, delegated_spend: Spend) -> MipsSpend {
        let mut spend = MipsSpend::new(delegated_spend);
        spend.members.insert(
            self.custody_hash,
            InnerPuzzleSpend::m_of_n(
                0,
                vec![],
                1,
                vec![self.custody_member_hash, self.finish_member_hash],
            ),
        );
        spend
    }

    /// The member outputs the conditions that finish the recovery, so the delegated spend doesn't need to do anything.
    fn finish_spend(&self, ctx: &mut SpendContext) -> Result<(Spend, MipsSpend)> {
        let delegated_spend = ctx.delegated_spend(Conditions::new())?;
        let mut spend = self.top_level_spend(delegated_spend);

        spend.members.insert(
            self.finish_member_hash,
            InnerPuzzleSpend::new(
                0,
                vec![Self::timelock_restriction(self.timelock)],
                Spend::new(self.finish_puzzle, NodePtr::NIL),
            ),
        );

        let timelock = ctx.curry(Timelock::new(self.timelock))?;
        spend.restrictions.insert(
            Timelock::new(self.timelock).curry_tree_hash(),
            Spend::new(timelock, NodePtr::NIL),
        );

        Ok((delegated_spend, spend))
    }

    fn cancel_spend(&self, ctx: &mut SpendContext) -> Result<(Spend, MipsSpend)> {
        let delegated_spend = ctx.delegated_spend(Conditions::new().create_coin(
            self.original_custody_hash,
            1,
            Memos::None,
        ))?;
        let mut spend = self.top_level_spend(delegated_spend);

        let member = ctx.curry(BlsMember::new(self.custody_key.pk))?;
        spend.members.insert(
            self.custody_member_hash,
            InnerPuzzleSpend::new(0, vec![], Spend::new(member, NodePtr::NIL)),
        );

        Ok((delegated_spend, spend))
    }
}

/// Finishing a recovery doesn't need a signature, since the member that finishes it outputs the conditions itself. So
/// the delegated spend is empty, and clear signing can't tell that the vault is recreated with the recovered custody.
#[rstest]
fn test_clear_signing_finish_recovery(
    #[values(false, true)] force_singleton_recreation: bool,
) -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let recovering = RecoveringVault::new(&mut ctx, force_singleton_recreation)?;
    let vault = mint_vault(&mut sim, &mut ctx, recovering.custody_hash)?;

    let (delegated_spend, spend) = recovering.finish_spend(&mut ctx)?;

    // This pins the current behaviour: since the vault is recreated by the member rather than the delegated spend,
    // there's no vault child, which is how a melted vault is shown. Nobody signs a finish, so this only matters to
    // a caller that summarises it anyway.
    let tx = parse_signing_vault(&mut ctx, &vault, delegated_spend)?;
    assert_eq!(tx.custody_hash, Some(recovering.custody_hash.into()));
    assert_eq!(tx.vault_child, None);
    assert!(tx.spends.is_empty());
    assert!(tx.drop_coins.is_empty());
    assert!(tx.asset_flows.is_empty());
    assert!(tx.authorization_path.is_empty());
    assert!(!tx.signs_messages());

    // The finish can only happen once the timelock has passed, which the summary doesn't show either.
    vault.spend(&mut ctx, &spend)?;
    let spend_bundle = SpendBundle::new(ctx.take(), Signature::default());
    let result = sim.new_transaction(spend_bundle.clone());
    assert!(
        matches!(
            result,
            Err(SimulatorError::Validation(
                ErrorCode::AssertSecondsRelativeFailed
            ))
        ),
        "{result:?}"
    );

    sim.pass_time(recovering.timelock);
    sim.create_block();
    let coin_states = sim.new_transaction(spend_bundle)?;

    // The vault is recreated with the recovered custody.
    let recovered_puzzle_hash: Bytes32 = SingletonArgs::curry_tree_hash(
        vault.info.launcher_id,
        recovering.recovered_custody_hash.into(),
    )
    .into();
    assert!(coin_states.values().any(|state| {
        state.coin.puzzle_hash == recovered_puzzle_hash
            && state.coin.amount == 1
            && state.spent_height.is_none()
    }));

    Ok(())
}

/// Cancelling a recovery is a spend by the custody keys, which return the vault to its original custody.
#[rstest]
fn test_clear_signing_cancel_recovery(
    #[values(false, true)] force_singleton_recreation: bool,
) -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let recovering = RecoveringVault::new(&mut ctx, force_singleton_recreation)?;
    let vault = mint_vault(&mut sim, &mut ctx, recovering.custody_hash)?;

    let (delegated_spend, spend) = recovering.cancel_spend(&mut ctx)?;

    let tx = parse_signing_vault(&mut ctx, &vault, delegated_spend)?;
    assert_eq!(tx.custody_hash, Some(recovering.custody_hash.into()));
    assert_eq!(
        tx.vault_child,
        Some(VaultOutput::new(recovering.original_custody_hash, 1))
    );
    assert!(tx.spends.is_empty());
    assert!(tx.asset_flows.is_empty());

    // The custody key signs the coin message calculated from what clear signing returns, and the cancellation doesn't
    // have to wait for the timelock.
    let signing_vault = tx.signing_vault.unwrap();
    let message = calculate_vault_coin_message(
        tx.delegated_puzzle_hash,
        signing_vault.coin.unwrap().coin_id(),
        sim.constants().agg_sig_me_additional_data,
    );
    let signature = sign(&recovering.custody_key.sk, message);

    vault.spend(&mut ctx, &spend)?;
    sim.new_transaction(SpendBundle::new(ctx.take(), signature))?;

    Ok(())
}

/// A vault receives at one p2 puzzle hash per nonce, but only nonce 0 is known unless the others are revealed.
#[rstest]
fn test_clear_signing_vault_nonces(#[values(false, true)] reveal: bool) -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let mut alice = TestVault::mint(&mut sim, &mut ctx, 1000)?;

    let p2 = P2Singleton::new(alice.info.launcher_id, 1);
    let second_p2_puzzle_hash: Bytes32 = p2.tree_hash().into();
    alice
        .p2_puzzles
        .insert(p2.tree_hash(), TestP2Puzzle::P2Singleton(p2));

    let known_p2_puzzle_hashes = if reveal {
        vec![alice.p2_puzzle_hash, second_p2_puzzle_hash]
    } else {
        vec![alice.p2_puzzle_hash]
    };

    let parse = |ctx: &mut SpendContext, coin_spends: &[CoinSpend], delegated_spend: Spend| {
        let mut reveals = Reveals::from_coin_spends(ctx, coin_spends)?;
        if reveal {
            reveals.reveal_vault_nonce(1);
        }
        anyhow::Ok(parse_vault_transaction(
            reveals,
            ctx,
            alice.info.launcher_id,
            delegated_spend,
        )?)
    };

    // Move the vault's XCH from its first address to its second.
    let result = alice.spend(
        &mut sim,
        &mut ctx,
        &[Action::send(
            Id::Xch,
            second_p2_puzzle_hash,
            1000,
            Memos::None,
        )],
    )?;
    let tx = parse(
        &mut ctx,
        &result.spend_bundle.coin_spends,
        result.delegated_spend,
    )?;

    assert_eq!(tx.p2_puzzle_hashes, known_p2_puzzle_hashes);
    assert_eq!(tx.spends.len(), 1);
    let child = &tx.spends[0].children[0];
    assert_eq!(child.memos.p2_puzzle_hash, second_p2_puzzle_hash);
    assert_eq!(child.transfer_type, TransferType::Sent);

    // Then spend it from the second address, which is verified whether or not the nonce is revealed, since the coin's
    // p2 puzzle is recognised as the vault's from its spend.
    let bob_puzzle_hash = Bytes32::new([2; 32]);
    let result = alice.spend(
        &mut sim,
        &mut ctx,
        &[Action::send(Id::Xch, bob_puzzle_hash, 1000, Memos::None)],
    )?;
    let tx = parse(
        &mut ctx,
        &result.spend_bundle.coin_spends,
        result.delegated_spend,
    )?;

    assert_eq!(tx.spends.len(), 1);
    let spend = &tx.spends[0];
    assert_eq!(spend.asset.coin().puzzle_hash, second_p2_puzzle_hash);
    let CustodyInfo::P2Singleton(custody) = &spend.custody else {
        panic!("expected a p2 singleton spend");
    };
    assert_eq!(custody.launcher_id, alice.info.launcher_id);
    assert_eq!(custody.nonce, 1);
    assert_eq!(custody.p2_puzzle_hash, second_p2_puzzle_hash);
    assert_eq!(spend.children[0].memos.p2_puzzle_hash, bob_puzzle_hash);

    // A payment to the second address that the vault asserts is only shown as received if the nonce is revealed.
    // Otherwise it's an external payment.
    let notarized_payment = NotarizedPayment::new(
        Bytes32::new([9; 32]),
        vec![Payment::new(second_p2_puzzle_hash, 500, Memos::None)],
    );
    let payment_hash = tree_hash_notarized_payment(&ctx, &notarized_payment);
    let settlement_solution = ctx.alloc(&SettlementPaymentsSolution::new(vec![
        notarized_payment.clone(),
    ]))?;
    let requested_payment = CoinSpend::new(
        Coin::new(Bytes32::default(), SETTLEMENT_PAYMENT_HASH.into(), 500),
        Program::from(SETTLEMENT_PAYMENT.to_vec()),
        ctx.serialize(&settlement_solution)?,
    );
    let delegated_spend = ctx.delegated_spend(
        Conditions::new()
            .assert_puzzle_announcement(announcement_id(
                SETTLEMENT_PAYMENT_HASH.into(),
                payment_hash,
            ))
            .create_coin(alice.info.custody_hash.into(), 1, Memos::None),
    )?;
    let tx = parse(&mut ctx, &[requested_payment], delegated_spend)?;

    assert_eq!(tx.asserted_payments.len(), 1);
    let xch = tx
        .asset_flows
        .iter()
        .find(|flow| flow.asset == ClearSigningAsset::Xch)
        .unwrap();

    if reveal {
        assert_eq!(tx.received_payments.len(), 1);
        assert_eq!(
            tx.received_payments[0].payment.puzzle_hash,
            second_p2_puzzle_hash
        );
        assert!(tx.external_payments.is_empty());
        assert_eq!((xch.received_amount, xch.paid_amount), (500, 0));
    } else {
        assert!(tx.received_payments.is_empty());
        assert_eq!(tx.external_payments.len(), 1);
        assert_eq!(
            tx.external_payments[0].payment.puzzle_hash,
            second_p2_puzzle_hash
        );
        assert_eq!((xch.received_amount, xch.paid_amount), (0, 500));
    }

    Ok(())
}

/// A coin spend whose puzzle reveal doesn't hash to its coin's puzzle hash would let a reveal describe a spend that
/// can't happen, such as a coin that receives the vault's message and outputs harmless conditions, while the real coin
/// does something else. So it's rejected, whether it's a spend of a coin or a requested payment.
#[rstest]
fn test_clear_signing_reveal_with_wrong_puzzle_hash(
    #[values(false, true)] requested_payment: bool,
) -> Result<()> {
    let mut sim = Simulator::new();
    let mut ctx = SpendContext::new();

    let alice = TestVault::mint(&mut sim, &mut ctx, 1000)?;
    let bob_puzzle_hash = Bytes32::new([2; 32]);

    let result = alice.partial_spend(
        &mut sim,
        &mut ctx,
        &[Action::send(Id::Xch, bob_puzzle_hash, 1000, Memos::None)],
    )?;

    let mut coin_spends = result.spend_bundle.coin_spends.clone();

    // The coin spend that the vault sends its message to.
    let index = coin_spends
        .iter()
        .position(|coin_spend| coin_spend.coin.puzzle_hash == alice.p2_puzzle_hash)
        .unwrap();

    // A puzzle that outputs its solution, which claims to pay the coin back to the vault.
    let fake_puzzle = ctx.alloc(&1)?;
    let fake_solution =
        ctx.alloc(&Conditions::new().create_coin(alice.p2_puzzle_hash, 1000, Memos::None))?;
    let fake_puzzle = ctx.serialize(&fake_puzzle)?;
    let fake_solution = ctx.serialize(&fake_solution)?;

    let coin_spend = if requested_payment {
        // A requested payment that claims to be a settlement payment to the vault.
        let notarized_payment = NotarizedPayment::new(
            Bytes32::new([9; 32]),
            vec![Payment::new(alice.p2_puzzle_hash, 1000, Memos::None)],
        );
        let solution = ctx.alloc(&SettlementPaymentsSolution::new(vec![notarized_payment]))?;
        CoinSpend::new(
            Coin::new(Bytes32::default(), SETTLEMENT_PAYMENT_HASH.into(), 1000),
            fake_puzzle,
            ctx.serialize(&solution)?,
        )
    } else {
        CoinSpend::new(coin_spends[index].coin, fake_puzzle, fake_solution)
    };

    if requested_payment {
        coin_spends.push(coin_spend.clone());
    } else {
        coin_spends[index] = coin_spend.clone();
    }

    assert!(matches!(
        Reveals::from_coin_spends(&mut ctx, &coin_spends),
        Err(DriverError::WrongPuzzleHash)
    ));

    let mut reveals = Reveals::default();
    assert!(matches!(
        reveals.reveal_coin_spend(&mut ctx, &coin_spend),
        Err(DriverError::WrongPuzzleHash)
    ));

    // The real coin spends are still accepted.
    let reveals = Reveals::from_coin_spends(&mut ctx, &result.spend_bundle.coin_spends)?;
    parse_vault_transaction(
        reveals,
        &mut ctx,
        alice.info.launcher_id,
        result.delegated_spend,
    )?;

    Ok(())
}
