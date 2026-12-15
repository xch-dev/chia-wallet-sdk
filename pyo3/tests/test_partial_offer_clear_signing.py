import pytest

from chia_wallet_sdk import (
    Action,
    Clvm,
    Coin,
    Id,
    MemberConfig,
    PartialOffer,
    PartialOfferAsset,
    PartialOfferBundle,
    PartialOfferInfo,
    Reveals,
    Signature,
    Simulator,
    SpendBundle,
    Spends,
    bls_member_hash,
    calculate_vault_coin_message,
    parse_vault_transaction,
    singleton_member_hash,
)

# The simulator validates signatures against testnet11's AGG_SIG_ME additional data.
GENESIS_CHALLENGE = bytes.fromhex("37a90eb5185a9c4439a91ddc98bbadce7b4feba060d50116a067de66bf236615")

CONFIG = MemberConfig().with_top_level(True)

# The vault authorizes a coin spend by sending it the tree hash of its delegated puzzle, from its puzzle to the coin id.
VAULT_MESSAGE_MODE = 23


class VaultWallet:
    """A vault with a BLS key, and one XCH coin at its first p2 puzzle hash."""

    def __init__(self, sim, clvm, amount):
        pair = sim.bls(amount + 1)
        self.sk = pair.sk
        self.pk = pair.pk

        mint = clvm.mint_vault(pair.coin.coin_id(), bls_member_hash(CONFIG, pair.pk, False), clvm.nil())
        self.vault = mint.vault
        self.p2_puzzle_hash = singleton_member_hash(CONFIG, self.vault.info.launcher_id, False)

        clvm.spend_coin(
            pair.coin,
            clvm.standard_spend(
                pair.pk,
                clvm.delegated_spend(mint.parent_conditions + [clvm.create_coin(self.p2_puzzle_hash, amount, None)]),
            ),
        )
        sim.spend_coins(clvm.coin_spends(), [pair.sk])

        self.coin = Coin(pair.coin.coin_id(), self.p2_puzzle_hash, amount)

    def build(self, clvm, spends, actions, wrap=None):
        """Spends the coins with the actions, authorizing each one with a message from the vault. A coin that isn't at
        the vault's p2 puzzle hash is spent with `wrap`, around the vault's p2 spend."""

        finished = spends.prepare(spends.apply(actions))

        conditions = [
            clvm.create_coin(self.vault.info.custody_hash, self.vault.coin.amount, None)
        ] + finished.unplaced_conditions()

        for pending in finished.pending_spends():
            coin = pending.coin()
            delegated_spend = clvm.delegated_spend(pending.conditions())
            conditions.append(
                clvm.send_message(VAULT_MESSAGE_MODE, delegated_spend.puzzle.tree_hash(), [clvm.alloc(coin.coin_id())])
            )

            mips = clvm.mips_spend(coin, delegated_spend)
            mips.singleton_member(
                CONFIG, self.vault.info.launcher_id, False, self.vault.info.custody_hash, self.vault.coin.amount
            )
            p2_spend = mips.spend(self.p2_puzzle_hash)
            finished.insert(coin.coin_id(), wrap(p2_spend) if wrap else p2_spend)

        finished.spend()

        delegated_spend = clvm.delegated_spend(conditions)
        mips = clvm.mips_spend(self.vault.coin, delegated_spend)
        mips.bls_member(CONFIG, self.pk, False)
        mips.spend_vault(self.vault)

        coin_spends = clvm.coin_spends()
        signature = self.sk.sign(
            calculate_vault_coin_message(
                delegated_spend.puzzle.tree_hash(), self.vault.coin.coin_id(), GENESIS_CHALLENGE
            )
        )

        self.vault = self.vault.child(self.vault.info.custody_hash, self.vault.coin.amount)

        return delegated_spend, coin_spends, SpendBundle(coin_spends, signature)

    def parse(self, clvm, delegated_spend, coin_spends, info, reverse=False):
        reveals = Reveals(clvm)

        if info is not None and not reverse:
            reveals.reveal_partial_offer(info)

        for coin_spend in reversed(coin_spends) if reverse else coin_spends:
            reveals.reveal_coin_spend(coin_spend)

        if info is not None and reverse:
            reveals.reveal_partial_offer(info)

        return parse_vault_transaction(clvm, reveals, self.vault.info.launcher_id, delegated_spend)


def terms(maker_puzzle_hash):
    """An offer of 600 XCH for 300 of a revocable CAT, with every optional term set."""

    info = PartialOfferInfo.from_amounts(
        PartialOfferAsset.xch(),
        PartialOfferAsset.cat(bytes([0x11] * 32), bytes([0x22] * 32)),
        maker_puzzle_hash,
        600,
        300,
    )
    info.min_requested_amount = 10
    info.required_fee = 2
    info.expiration = 2000000000
    return info


def create(clvm, alice, info):
    spends = Spends(clvm, alice.p2_puzzle_hash)
    spends.add_xch(alice.coin)
    return alice.build(clvm, spends, [Action.send(Id.xch(), info.p2_puzzle_hash(), 600, info.creation_memos(clvm))])


def summary(tx):
    """The terms and amounts that a signer would show, which shouldn't depend on the order of anything revealed."""

    lines = []

    for spend in tx.spends:
        lines.append(f"spend {spend.asset.coin().amount} {spend.partial_offer is not None}")

        for child in spend.children:
            partial_offer = child.transfer_type.as_partial_offer()
            shown = partial_offer.p2_puzzle_hash().hex() if partial_offer else "-"
            lines.append(f"child {child.memos.p2_puzzle_hash.hex()} {child.asset.coin().amount} {shown}")

    for flow in tx.asset_flows:
        lines.append(
            f"flow {flow.asset.is_xch()} {flow.input_amount} {flow.output_amount} {flow.received_amount} "
            f"{flow.paid_amount} {flow.unaccounted_amount}"
        )

    lines.append(f"fee {tx.reserved_fee}")
    return sorted(lines)


def offer_child(tx, info):
    return next(child for child in tx.spends[0].children if child.memos.p2_puzzle_hash == info.p2_puzzle_hash())


def test_create_partial_offer():
    sim = Simulator()
    clvm = Clvm()

    alice = VaultWallet(sim, clvm, 1000)
    info = terms(alice.p2_puzzle_hash)
    delegated_spend, coin_spends, spend_bundle = create(clvm, alice, info)

    # Without the reveal, it's a send to an unknown puzzle hash.
    unrevealed = alice.parse(clvm, delegated_spend, coin_spends, None)
    assert offer_child(unrevealed, info).transfer_type.is_sent()

    tx = alice.parse(clvm, delegated_spend, coin_spends, info)
    child = offer_child(tx, info)
    assert child.asset.coin().amount == 600
    assert child.asset.coin().puzzle_hash == info.puzzle_hash()

    shown = child.transfer_type.as_partial_offer()
    assert shown is not None
    assert shown.offered_asset.is_xch()
    assert shown.requested_asset.asset_id() == bytes([0x11] * 32)
    assert shown.requested_asset.hidden_puzzle_hash() == bytes([0x22] * 32)
    assert shown.price.price_precision == 2
    assert shown.price.precision == 1
    assert shown.requested_amount(600) == 300
    assert shown.min_requested_amount == 10
    assert shown.required_fee == 2
    assert shown.expiration == 2000000000
    assert shown.maker_puzzle_hash == alice.p2_puzzle_hash

    [flow] = tx.asset_flows
    assert flow.input_amount == 1000
    assert flow.output_amount == 1000
    assert flow.unaccounted_amount == 0

    assert summary(alice.parse(clvm, delegated_spend, coin_spends, info, reverse=True)) == summary(tx)

    sim.new_transaction(spend_bundle)


def test_create_partial_offer_wrong_maker():
    sim = Simulator()
    clvm = Clvm()

    alice = VaultWallet(sim, clvm, 1000)
    bob = VaultWallet(sim, clvm, 0)
    info = terms(bob.p2_puzzle_hash)
    delegated_spend, coin_spends, _ = create(clvm, alice, info)

    with pytest.raises(Exception, match="maker"):
        alice.parse(clvm, delegated_spend, coin_spends, info)


def test_cancel_partial_offer():
    sim = Simulator()
    clvm = Clvm()

    alice = VaultWallet(sim, clvm, 1000)
    info = terms(alice.p2_puzzle_hash)
    _, _, spend_bundle = create(clvm, alice, info)
    sim.new_transaction(spend_bundle)

    coin = Coin(alice.coin.coin_id(), info.puzzle_hash(), 600)
    partial_offer = PartialOffer(coin, None, info)

    # The vault claws the coin back with the maker path, which is its own p2 spend.
    spends = Spends(clvm, alice.p2_puzzle_hash)
    spends.add_xch(coin)
    delegated_spend, coin_spends, spend_bundle = alice.build(
        clvm,
        spends,
        [Action.send(Id.xch(), alice.p2_puzzle_hash, 600)],
        wrap=partial_offer.claw_back_spend,
    )

    # Without the reveal, the vault authorizes the spend of a coin whose p2 puzzle isn't recognized.
    with pytest.raises(Exception):
        alice.parse(clvm, delegated_spend, coin_spends, None)

    tx = alice.parse(clvm, delegated_spend, coin_spends, info)
    [cancel] = tx.spends
    assert cancel.asset.coin().coin_id() == coin.coin_id()
    assert cancel.partial_offer is not None
    assert cancel.partial_offer.p2_puzzle_hash() == info.p2_puzzle_hash()
    assert cancel.custody.as_p2_singleton() is not None

    # The value returns to the vault.
    [child] = cancel.children
    assert child.transfer_type.is_sent()
    assert child.memos.p2_puzzle_hash == alice.p2_puzzle_hash
    assert child.asset.coin().amount == 600

    [flow] = tx.asset_flows
    assert flow.input_amount == 600
    assert flow.output_amount == 600
    assert flow.unaccounted_amount == 0

    assert summary(alice.parse(clvm, delegated_spend, coin_spends, info, reverse=True)) == summary(tx)

    sim.new_transaction(spend_bundle)


def test_take_partial_offer():
    sim = Simulator()
    clvm = Clvm()

    # Alice issues 100 of a CAT, and offers it for 50 XCH.
    alice = sim.bls(100)
    issue = Spends(clvm, alice.puzzle_hash)
    issue.add_xch(alice.coin)
    issued = issue.prepare(issue.apply([Action.single_issue_cat(None, 100)]))
    for pending in issued.pending_spends():
        issued.insert(
            pending.coin().coin_id(), clvm.standard_spend(alice.pk, clvm.delegated_spend(pending.conditions()))
        )
    outputs = issued.spend()
    sim.spend_coins(clvm.coin_spends(), [alice.sk])
    cat = outputs.cat(outputs.cats()[0])[0]
    asset_id = cat.info.asset_id

    info = PartialOfferInfo.from_amounts(
        PartialOfferAsset.cat(asset_id, None), PartialOfferAsset.xch(), alice.puzzle_hash, 100, 50
    )
    info.required_fee = 1

    make = Spends(clvm, alice.puzzle_hash)
    make.add_cat(cat)
    made = make.prepare(
        make.apply([Action.send(Id.existing(asset_id), info.p2_puzzle_hash(), 100, info.creation_memos(clvm))])
    )
    for pending in made.pending_spends():
        made.insert(pending.coin().coin_id(), clvm.standard_spend(alice.pk, clvm.delegated_spend(pending.conditions())))
    made.spend()
    maker_coin_spends = clvm.coin_spends()
    bundle = PartialOfferBundle.from_maker_spend_bundle(
        clvm, SpendBundle(maker_coin_spends, Signature.infinity()), info
    )
    sim.spend_coins(maker_coin_spends, [alice.sk])

    # Bob's vault pays 20 XCH (and the required fee) for 40 of the CAT. The maker's spends are already on chain.
    bob = VaultWallet(sim, clvm, 100)
    fill = PartialOfferBundle.from_coin(clvm, bundle.partial_offer()).fill(20)
    assert fill.offered_amount == 40

    spends = Spends(clvm, bob.p2_puzzle_hash)
    spends.add_offered_coins(fill.offer)
    spends.add_xch(bob.coin)
    delegated_spend, coin_spends, spend_bundle = bob.build(clvm, spends, fill.actions())
    taken = fill.offer.take(spend_bundle)

    # Revealing the fill and the partial offer as well doesn't change what's shown.
    tx = bob.parse(clvm, delegated_spend, taken.coin_spends, info)
    assert summary(bob.parse(clvm, delegated_spend, coin_spends, None)) == summary(tx)
    assert summary(bob.parse(clvm, delegated_spend, taken.coin_spends, info, reverse=True)) == summary(tx)

    # The partial offer coin is spent by anyone through the fill path, so the vault doesn't verify it.
    assert all(spend.partial_offer is None for spend in tx.spends)

    # The vault receives 40 of the CAT, and pays 20 XCH to the maker.
    [received] = [payment for payment in tx.received_payments if not payment.asset.is_xch()]
    assert received.payment.amount == 40

    [paid] = [payment for payment in tx.external_payments if payment.asset.is_xch()]
    assert paid.payment.amount == 20
    assert paid.payment.puzzle_hash == alice.puzzle_hash

    # The required fee is reserved by the fill path, which the maker path could replace, so the vault's XCH that pays
    # it is unaccounted for.
    [xch] = [flow for flow in tx.asset_flows if flow.asset.is_xch()]
    assert xch.paid_amount == 20
    assert xch.unaccounted_amount == 1
    assert tx.reserved_fee == 0

    sim.new_transaction(taken)
