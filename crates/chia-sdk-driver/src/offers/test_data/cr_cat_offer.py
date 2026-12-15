# Generates cr_cat_offer.hex with chia-blockchain (run with its virtualenv).

from chia_rs import Coin, G2Element
from chia_rs.sized_bytes import bytes32
from chia_rs.sized_ints import uint64
from chia.types.blockchain_format.program import Program
from chia.types.coin_spend import make_spend
from chia.wallet.lineage_proof import LineageProof
from chia.wallet.outer_puzzles import construct_puzzle
from chia.wallet.puzzle_drivers import PuzzleInfo
from chia.wallet.puzzles.puzzle_drivers import ACSSolution, NilSolution, UnknownPuzzle
from chia.wallet.conditions import CreateCoin
from chia.wallet.trading.offer import OFFER_MOD, OFFER_MOD_HASH
from chia.wallet.vc_wallet.cr_cat_drivers import CRCAT, CredentialRestrictionLayer, ProofsChecker, PendingApprovalPuzzle
from chia.wallet.wallet_spend_bundle import WalletSpendBundle
from chia.wallet.cat_wallet.cat_utils import CATPuzzle

providers = [bytes32([1] * 32), bytes32([2] * 32)]
checker = ProofsChecker(["foo", "bar"])
req_asset = bytes32([10] * 32)
off_asset = bytes32([11] * 32)

# Requested CR-CAT, as chia-blockchain's trade manager makes it
driver = PuzzleInfo({
    "type": "CAT",
    "tail": "0x" + req_asset.hex(),
    "also": {
        "type": "credential restricted",
        "authorized_providers": ["0x" + p.hex() for p in providers],
        "proofs_checker": checker.program,
    },
})
placeholder_puzzle = construct_puzzle(driver, OFFER_MOD)
maker_ph = bytes32([6] * 32)
pending_ph = PendingApprovalPuzzle(target_puzzle_hash=maker_ph, amount=uint64(1000)).tree_hash
nonce = bytes32([7] * 32)
placeholder = make_spend(
    Coin(bytes32.zeros, placeholder_puzzle.get_tree_hash(), uint64(0)),
    placeholder_puzzle,
    Program.to([[nonce, [pending_ph, 1000, [maker_ph]]]]),
)

# Offered CR-CAT: an ACS-owned CR-CAT spent (without a VC authorization) to the settlement puzzle
ACS = UnknownPuzzle(known_program=Program.to(1))
cr_layer = CredentialRestrictionLayer(authorized_providers=providers, proofs_checker=checker, inner_puzzle=ACS)
cat_puzzle = CATPuzzle(tail_hash=off_asset, inner_puzzle=cr_layer)
# The parent is a CR-CAT with the same puzzle, so the lineage proof is valid
parent = Coin(bytes32([13] * 32), cat_puzzle.tree_hash, uint64(500))
coin = Coin(parent.name(), cat_puzzle.tree_hash, uint64(500))
crcat = CRCAT(coin=coin, tail_hash=off_asset, lineage_proof=LineageProof(bytes32([13] * 32), cr_layer.tree_hash, uint64(500)), inner_puzzle=cr_layer)
_, spends, children = CRCAT.spend_many(
    [(crcat, 0, ACSSolution(conditions=[CreateCoin(OFFER_MOD_HASH, uint64(300)), CreateCoin(ACS.tree_hash, uint64(200), [ACS.tree_hash])]))],
    checker.program.uncurry()[1].at("f"), NilSolution(), providers[0], bytes32([15] * 32), None,
)
bundle = WalletSpendBundle([placeholder, *spends], G2Element())
print("BUNDLE", bytes(bundle).hex())
print("PLACEHOLDER_PH", placeholder_puzzle.get_tree_hash().hex())
print("OFFERED", [c.coin.name().hex() for c in children])
print("OFFERED_PH", [c.coin.puzzle_hash.hex() for c in children])
print("PENDING_PH", pending_ph.hex())
for cs in bundle.coin_spends[1:]:
    Program.from_serialized(cs.puzzle_reveal).run(Program.from_serialized(cs.solution))
    print("RUN_OK")
