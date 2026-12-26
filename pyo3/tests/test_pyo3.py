import asyncio

import pytest

from chia_wallet_sdk import (
    Action,
    AggSigConstants,
    Clvm,
    EntrySlot,
    Id,
    InnerPuzzleMemo,
    K1Pair,
    LineageProof,
    MemberConfig,
    MemberMemo,
    MemoKind,
    MipsMemo,
    MipsMemoContext,
    MofNMemo,
    PeerSimulator,
    PublicKey,
    R1Pair,
    RestrictionMemo,
    Reveals,
    RewardDistributorEntrySlotValue,
    RunCatTail,
    Signature,
    Simulator,
    SpendBundle,
    Spends,
    VaultMessageProof,
    WrapperMemo,
    bls_member_hash,
    calculate_vault_coin_message,
    calculate_vault_puzzle_message,
    force_1_of_2_restriction,
    k1_member_hash,
    m_of_n_hash,
    parse_vault_transaction,
    prevent_vault_side_effects_restriction,
    r1_member_hash,
    sha256,
    singleton_member_hash,
    timelock_restriction,
    to_hex,
    tree_hash_pair,
    vault_message_envelope,
    verify_vault_signed_message,
)


def test_alloc():
    clvm = Clvm()

    program = clvm.alloc(
        [
            clvm.nil(),
            PublicKey.infinity(),
            "Hello, world!",
            42,
            100,
            True,
            bytes([1, 2, 3]),
            bytes.fromhex("00" * 32),
            None,
            None,
            RunCatTail(None, clvm.nil(), clvm.nil()),
        ]
    )

    assert (
        to_hex(program.serialize())
        == "ff80ffb0c00000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000ff8d48656c6c6f2c20776f726c6421ff2aff64ff01ff83010203ffa00000000000000000000000000000000000000000000000000000000000000000ff80ff80ffff33ff80ff818fff80ff808080"
    )


def test_alloc_small_int_list():
    clvm = Clvm()

    # Lists and tuples of integers that fit in a byte aren't byte strings
    assert to_hex(clvm.alloc([52, 100]).serialize()) == "ff34ff6480"
    assert to_hex(clvm.alloc([52, 256]).serialize()) == "ff34ff82010080"
    assert to_hex(clvm.alloc([1, [2, 3]]).serialize()) == "ff01ffff02ff038080"
    assert to_hex(clvm.alloc([True, False]).serialize()) == "ff01ff8080"
    assert to_hex(clvm.alloc((1, 2)).serialize()) == "ff0102"
    assert to_hex(clvm.alloc([]).serialize()) == "80"
    assert to_hex(clvm.alloc(()).serialize()) == "80"
    assert to_hex(clvm.alloc((1, (2, ()))).serialize()) == "ff01ff0280"

    # Other tuples are pairs, so they need exactly 2 items
    for value in [(5,), (1, 2, 3)]:
        with pytest.raises(TypeError):
            clvm.alloc(value)

    # Bytes are still atoms
    assert to_hex(clvm.alloc(bytes([52, 100])).serialize()) == "823464"
    assert to_hex(clvm.alloc(bytearray([52, 100])).serialize()) == "823464"


def member_node(clvm, key, restrictions=[]):
    return InnerPuzzleMemo(
        0, restrictions, MemoKind.member(MemberMemo.k1(clvm, key, True, True))
    )


def test_vault_custody_memo_round_trip():
    clvm = Clvm()
    custody_keys = [pair.pk for pair in K1Pair.many_from_seed(1, 2)]
    recovery_key = K1Pair.from_seed(3).pk
    clawback_timelock = 3600

    # Mirrors `getVaultInternals` in ent-wallet for a 2 of 2 custody and single recovery key.
    config = MemberConfig()
    custody_hashes = sorted(k1_member_hash(config, key, True) for key in custody_keys)
    custody_hash = m_of_n_hash(config, 2, custody_hashes)
    timelock = timelock_restriction(clawback_timelock)
    member_validator_list_hash = tree_hash_pair(
        timelock.puzzle_hash, clvm.nil().tree_hash()
    )
    recovery_config = config.with_restrictions(
        [
            force_1_of_2_restriction(
                custody_hash, 0, member_validator_list_hash, clvm.nil().tree_hash()
            ),
            *prevent_vault_side_effects_restriction(),
        ]
    )
    recovery_hash = k1_member_hash(recovery_config, recovery_key, True)
    expected = m_of_n_hash(config.with_top_level(True), 1, [custody_hash, recovery_hash])

    # Mirrors `getVaultMipsMemoListBytes` in ent-wallet.
    custody_nodes = sorted(
        (member_node(clvm, key) for key in custody_keys),
        key=lambda node: node.inner_puzzle_hash(False),
    )
    custody = InnerPuzzleMemo(0, [], MemoKind.m_of_n(MofNMemo(2, custody_nodes)))
    force_1_of_2 = WrapperMemo.force_1_of_2_restricted_variable(
        clvm,
        custody.inner_puzzle_hash(False),
        0,
        [RestrictionMemo.timelock(clvm, clawback_timelock, True)],
    )
    recovery = member_node(
        clvm,
        recovery_key,
        [
            RestrictionMemo.enforce_delegated_puzzle_wrappers(
                clvm,
                [
                    force_1_of_2,
                    *WrapperMemo.prevent_vault_side_effects(clvm, True),
                ],
            )
        ],
    )
    memo = MipsMemo(
        InnerPuzzleMemo(0, [], MemoKind.m_of_n(MofNMemo(1, [custody, recovery])))
    )
    memo_list = clvm.alloc([clvm.mips_memo(memo)]).serialize()

    parsed = clvm.deserialize(memo_list).first().parse_mips_memo()
    assert parsed is not None
    assert parsed.inner_puzzle_hash() == expected
    assert clvm.alloc([clvm.mips_memo(parsed)]).serialize() == memo_list

    ctx = MipsMemoContext()
    [parsed_custody, parsed_recovery] = parsed.inner_puzzle.kind.as_m_of_n().items

    for item in parsed_custody.kind.as_m_of_n().items:
        member = item.kind.as_member().parse(ctx)
        assert member is not None
        assert member.as_k1() is not None
        assert member.fast_forward()

    member = parsed_recovery.kind.as_member().parse(ctx)
    assert member is not None
    assert member.as_k1().to_bytes() == recovery_key.to_bytes()
    assert member.as_r1() is None

    [restriction] = parsed_recovery.restrictions
    parsed_restriction = restriction.parse(ctx)
    assert parsed_restriction is not None
    assert parsed_restriction.as_timelock() is None

    wrappers = [
        wrapper.parse(ctx)
        for wrapper in parsed_restriction.as_enforce_delegated_puzzle_wrappers()
    ]
    force_1_of_2 = wrappers[0].as_force_1_of_2_restricted_variable()
    assert force_1_of_2.left_side_subtree_hash == custody_hash
    assert [
        restriction.parse(ctx).as_timelock() for restriction in force_1_of_2.restrictions
    ] == [clawback_timelock]
    assert [wrapper.as_prevent_condition_opcode() for wrapper in wrappers[1:5]] == [
        60,
        62,
        66,
        67,
    ]
    assert wrappers[5].is_prevent_multiple_create_coins()


def test_malformed_mips_memo():
    clvm = Clvm()
    memo = clvm.mips_memo(
        MipsMemo(member_node(clvm, K1Pair.from_seed(1).pk))
    )
    inner = memo.rest().first()

    assert memo.parse_mips_memo() is not None
    assert clvm.alloc(["CHIP-0042", inner]).parse_mips_memo() is None
    assert clvm.alloc(["CHIP-0043"]).parse_mips_memo() is None

def test_clear_signing_vault_transaction():
    clvm = Clvm()

    launcher_id = bytes([1] * 32)
    custody_hash = bytes([2] * 32)

    delegated_spend = clvm.delegated_spend([clvm.create_coin(custody_hash, 1, None)])
    delegated_puzzle_hash = delegated_spend.puzzle.tree_hash()

    tx = parse_vault_transaction(clvm, Reveals(clvm), launcher_id, delegated_spend)

    assert tx.vault_child is not None
    assert tx.vault_child.custody_hash == custody_hash
    assert tx.vault_child.amount == 1
    assert tx.spends == []
    assert tx.delegated_puzzle_hash == delegated_puzzle_hash
    assert len(tx.p2_puzzle_hashes) == 1

    vault_puzzle_hash = bytes([3] * 32)
    coin_id = bytes([4] * 32)
    genesis_challenge = bytes([5] * 32)

    assert (
        calculate_vault_puzzle_message(delegated_puzzle_hash, vault_puzzle_hash)
        == delegated_puzzle_hash + vault_puzzle_hash
    )
    assert (
        calculate_vault_coin_message(delegated_puzzle_hash, coin_id, genesis_challenge)
        == delegated_puzzle_hash + coin_id + genesis_challenge
    )


def test_clear_signing_action_system_vault_transaction():
    sim = Simulator()
    clvm = Clvm()

    config = MemberConfig().with_top_level(True)
    key = sim.bls(0)
    funding = sim.bls(1001)
    bob = sim.bls(0)

    # Mint a vault with a BLS key, and fund its first address.
    mint = clvm.mint_vault(
        funding.coin.coin_id(), bls_member_hash(config, key.pk, False), clvm.nil()
    )
    vault = mint.vault
    launcher_id = vault.info.launcher_id
    custody_hash = vault.info.custody_hash
    p2_puzzle_hash = singleton_member_hash(config, launcher_id, False)

    clvm.spend_coin(
        funding.coin,
        clvm.standard_spend(
            funding.pk,
            clvm.delegated_spend(
                mint.parent_conditions + [clvm.create_coin(p2_puzzle_hash, 1000, None)]
            ),
        ),
    )
    sim.spend_coins(clvm.coin_spends(), [funding.sk])

    # Issue a CAT and pay Bob, with the vault sending a message to each coin it spends.
    spends = Spends(clvm, p2_puzzle_hash)
    for coin in sim.unspent_coins(p2_puzzle_hash, False):
        spends.add_xch(coin)

    actions = [
        Action.single_issue_cat(None, 600),
        Action.send(Id.xch(), bob.puzzle_hash, 300, None),
        Action.fee(100),
    ]
    finished = spends.prepare(spends.apply(actions))

    conditions = [clvm.create_coin(custody_hash, 1, None)] + finished.unplaced_conditions()

    for pending in finished.pending_spends():
        coin = pending.coin()
        delegated_spend = clvm.delegated_spend(pending.conditions())
        conditions.append(
            clvm.send_message(
                23, delegated_spend.puzzle.tree_hash(), [clvm.alloc(coin.coin_id())]
            )
        )
        mips = clvm.mips_spend(coin, delegated_spend)
        mips.singleton_member(config, launcher_id, False, custody_hash, 1)
        finished.insert(coin.coin_id(), mips.spend(pending.p2_puzzle_hash()))

    outputs = finished.spend()
    [cat] = outputs.cat(Id.new(0))

    delegated_spend = clvm.delegated_spend(conditions)
    mips = clvm.mips_spend(vault.coin, delegated_spend)
    mips.bls_member(config, key.pk, False)
    mips.spend_vault(vault)
    coin_spends = clvm.coin_spends()

    tx = parse_vault_transaction(
        clvm, Reveals.from_coin_spends(clvm, coin_spends), launcher_id, delegated_spend
    )

    assert tx.vault_child is not None
    assert tx.vault_child.custody_hash == custody_hash
    assert tx.reserved_fee == 100
    assert len(tx.issuances) == 1
    assert tx.issuances[0].asset_id == cat.info.asset_id
    assert tx.issuances[0].kind.is_unknown()
    assert not tx.issuances[0].verified

    children = [child for spend in tx.spends for child in spend.children]
    assert any(
        child.memos.p2_puzzle_hash == bob.puzzle_hash
        and child.asset.coin().amount == 300
        and child.transfer_type.is_sent()
        for child in children
    )
    assert any(
        child.asset.as_cat() is not None
        and child.asset.as_cat().coin.coin_id() == cat.coin.coin_id()
        for child in children
    )

    [xch] = [flow for flow in tx.asset_flows if flow.asset.is_xch()]
    assert xch.input_amount == 1000
    assert xch.output_amount == 300
    assert xch.melted_amount == 600
    assert xch.unaccounted_amount == 0

    # The vault's key signs the coin message calculated from the summary.
    message = calculate_vault_coin_message(
        tx.delegated_puzzle_hash, vault.coin.coin_id(), AggSigConstants.testnet11().me()
    )
    sim.new_transaction(SpendBundle(coin_spends, key.sk.sign(message)))

    assert len(sim.unspent_coins(bob.puzzle_hash, False)) == 2


def test_vault_message_proof():
    clvm = Clvm()

    r1 = R1Pair.from_seed(1)
    config = MemberConfig().with_top_level(True)
    custody_hash = r1_member_hash(config, r1.pk, True)

    vault = clvm.mint_vault(bytes([1] * 32), custody_hash, clvm.nil()).vault

    # The launcher spend isn't part of the proof.
    clvm.coin_spends()

    messages = [b"hello", b"\xff\x00"]
    envelope = vault_message_envelope(clvm, vault, messages)

    tx = parse_vault_transaction(clvm, Reveals(clvm), vault.info.launcher_id, envelope)
    assert tx.signed_messages == messages
    assert tx.vault_child.custody_hash == custody_hash

    message = sha256(
        calculate_vault_puzzle_message(envelope.puzzle.tree_hash(), vault.coin.puzzle_hash)
    )

    mips = clvm.mips_spend(vault.coin, envelope)
    mips.r1_member(config, r1.pk, r1.sk.sign_prehashed(message), True)

    # The vault is spent like any other transaction, and the signed spend is the proof.
    mips.spend_vault(vault)
    proof = VaultMessageProof(clvm.coin_spends()[0], Signature.infinity(), [])

    encoded = proof.encode_string()
    assert encoded.startswith("vaultsig1")

    for decoded in [VaultMessageProof.decode_string(encoded), VaultMessageProof.decode(proof.encode())]:
        assert verify_vault_signed_message(decoded, vault.info.launcher_id, custody_hash, bytes(32)) == messages

    try:
        verify_vault_signed_message(proof, bytes(32), custody_hash, bytes(32))
        assert False, "expected the wrong launcher id to be rejected"
    except Exception:
        pass


def test_sign_with_required_signatures():
    sim = Simulator()
    clvm = Clvm()

    alice = sim.bls(1)

    clvm.spend_coin(
        alice.coin,
        clvm.standard_spend(
            alice.pk,
            clvm.delegated_spend([clvm.create_coin(alice.puzzle_hash, 1, None)]),
        ),
    )

    coin_spends = clvm.coin_spends()
    constants = AggSigConstants.testnet11()
    required = clvm.required_signatures(coin_spends, constants)

    assert len(required.bls) == 1
    assert len(required.secp) == 0

    [item] = required.bls
    assert item.coin_id == alice.coin.coin_id()
    assert item.domain_string == constants.me()
    assert item.message() == item.raw_message + alice.coin.coin_id() + constants.me()

    signature = Signature.aggregate([alice.sk.sign(item.message())])
    sim.new_transaction(SpendBundle(coin_spends, signature))

    assert len(sim.unspent_coins(alice.puzzle_hash, False)) == 1


def test_required_signatures_puzzle_hash_mismatch():
    sim = Simulator()
    clvm = Clvm()

    alice = sim.bls(1)
    bob = sim.bls(1)

    clvm.spend_coin(
        alice.coin,
        clvm.standard_spend(
            bob.pk,
            clvm.delegated_spend([clvm.create_coin(alice.puzzle_hash, 1, None)]),
        ),
    )

    with pytest.raises(Exception, match="does not match coin puzzle hash"):
        clvm.required_signatures(clvm.coin_spends(), AggSigConstants.testnet11())


def sign_standard_spend(pair, amount):
    """Spends the coin to a new coin of `amount` with the same puzzle hash, signed for
    testnet11, which the peer simulator uses."""
    clvm = Clvm()
    delegated = clvm.delegated_spend([clvm.create_coin(pair.puzzle_hash, amount)])
    clvm.spend_standard_coin(pair.coin, pair.pk, delegated)
    coin_spends = clvm.coin_spends()
    required = clvm.required_signatures(coin_spends, AggSigConstants.testnet11())
    return SpendBundle(
        coin_spends,
        Signature.aggregate([pair.sk.sign(item.message()) for item in required.bls]),
    )


def test_peer_simulator():
    async def run():
        sim = await PeerSimulator.start()
        peer = await sim.connect()
        assert peer.socket_addr() == sim.socket_addr()

        alice = await sim.bls(1000)
        coin_id = alice.coin.coin_id()

        updates = await peer.register_for_coin_updates([coin_id], 0)
        assert len(updates.coin_states) == 1

        spend_bundle = sign_standard_spend(alice, 900)

        ack = await peer.send_transaction(spend_bundle)
        assert ack.status == 1
        assert ack.error is None

        while True:
            event = await peer.next()
            assert event is not None
            if event.coin_state_update is not None:
                break
        assert any(
            item.coin.coin_id() == coin_id
            for item in event.coin_state_update.items
        )

        children = await peer.request_children(coin_id)
        assert [state.coin.amount for state in children.coin_states] == [900]

        assert (await peer.request_peers()).peer_list == []

        await peer.close()
        with pytest.raises(Exception):
            await peer.request_peers()

    asyncio.run(run())


@pytest.mark.parametrize("counter", [0, -1, -129, 2**64 - 1, 2**64, -(2**200)])
def test_entry_slot_counter(counter):
    clvm = Clvm()
    payout = b"\x02" * 32
    value = RewardDistributorEntrySlotValue(counter, payout, 5, 7)
    assert value.counter == counter

    proof = LineageProof(b"\x03" * 32, b"\x04" * 32, 1)
    slot = EntrySlot.new(proof, b"\x01" * 32, value)
    assert slot.value.counter == counter
    expected = clvm.pair(
        clvm.alloc(counter),
        clvm.pair(clvm.alloc(payout), clvm.pair(clvm.alloc(5), clvm.alloc(7))),
    )
    assert slot.value_hash() == expected.tree_hash()


def test_peer_simulator_mempool():
    async def run():
        sim = await PeerSimulator.start_with_mempool()
        peer = await sim.connect_with_mempool_updates()

        alice = await sim.bls(1000)
        coin_id = alice.coin.coin_id()
        await peer.register_for_ph_updates([alice.puzzle_hash], 0)

        height = await sim.height()
        spend_bundle = sign_standard_spend(alice, 900)
        transaction_id = spend_bundle.hash()
        assert (await peer.send_transaction(spend_bundle)).status == 1

        async def next_added():
            while True:
                event = await peer.next()
                assert event is not None
                if event.mempool_items_added is not None:
                    return event.mempool_items_added

        added = await asyncio.wait_for(next_added(), timeout=30)
        assert added.transaction_ids == [transaction_id]

        pending = await sim.coin_state(coin_id)
        assert pending is not None
        assert pending.spent_height is None

        transaction = await peer.request_transaction(transaction_id)
        assert transaction.transaction.hash() == transaction_id

        assert len(await sim.farm_block(1)) == 1
        assert await sim.height() == height + 1
        assert (await sim.coin_state(coin_id)).spent_height == height + 1

    asyncio.run(run())
