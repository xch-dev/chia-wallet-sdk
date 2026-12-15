import test from "ava";

import {
  Cat,
  CatAssetInfo,
  CatInfo,
  CatSpend,
  Clvm,
  Coin,
  CreatedDid,
  PendingApproval,
  PublicKey,
  Simulator,
  VcProofs,
  standardPuzzleHash,
  vcAuthorizationMessage,
} from "../index.js";

test("issues a cr-cat pending approval and claims it with a vc", (t) => {
  const sim = new Simulator();
  const clvm = new Clvm();

  const provider = sim.bls(1n);
  const owner = sim.bls(1n);
  const issuer = sim.bls(100n);

  // The provider DID gives the owner's VC the "kyc" proof
  const { did, parentConditions: didParentConditions } = createDid(
    clvm,
    provider.coin.coinId(),
    provider.pk,
  );
  clvm.spendStandardCoin(
    provider.coin,
    provider.pk,
    clvm.delegatedSpend(didParentConditions),
  );

  const { vc: eveVc, parentConditions } = clvm.mintVc(
    owner.coin.coinId(),
    did.info.launcherId,
    owner.puzzleHash,
    null,
  );
  clvm.spendStandardCoin(
    owner.coin,
    owner.pk,
    clvm.delegatedSpend(parentConditions),
  );

  const proofs = VcProofs.fromFlags(["kyc"]);
  t.deepEqual(proofs.keys(), ["kyc"]);
  t.is(proofs.value("kyc"), "1");

  let vc = clvm.spendVc(
    eveVc,
    clvm.standardSpend(
      owner.pk,
      clvm.delegatedSpend([
        clvm.createCoin(owner.puzzleHash, 1n, null),
        eveVc.newProofsMagicCondition(
          clvm,
          proofs.treeHash(),
          did.info.innerPuzzleHash(),
        ),
      ]),
    ),
  )!;
  clvm.spendDid(
    did,
    clvm.standardSpend(
      provider.pk,
      clvm.delegatedSpend([
        clvm.createCoin(did.info.innerPuzzleHash(), 1n, null),
        clvm.createPuzzleAnnouncement(
          eveVc.newProofsAnnouncement(proofs.treeHash()),
        ),
      ]),
    ),
  );
  sim.spendCoins(clvm.coinSpends(), [provider.sk, owner.sk]);
  t.deepEqual(vc.info.proofHash, proofs.treeHash());

  // A CR-CAT that requires the "kyc" proof from the provider
  const restriction = clvm.credentialRestrictionWithFlags(
    [did.info.launcherId],
    ["kyc"],
  );
  t.deepEqual(clvm.credentialRestrictionAuthorizedProviders(restriction), [
    did.info.launcherId,
  ]);
  t.deepEqual(clvm.credentialRestrictionFlags(restriction), ["kyc"]);

  // Issue it to the pending approval puzzle of the owner, the way an offer requests CR-CATs
  const tail = clvm.nil();
  const assetId = tail.treeHash();
  const pending = new PendingApproval(owner.puzzleHash, 100n);
  t.deepEqual(
    clvm
      .spendPendingApproval(pending, owner.puzzleHash)
      .puzzle.puzzle()
      .parsePendingApproval()?.targetPuzzleHash,
    owner.puzzleHash,
  );

  const pendingInfo = new CatInfo(
    assetId,
    null,
    pending.puzzleHash(),
    restriction,
  );
  t.deepEqual(
    pendingInfo.innerPuzzleHash(),
    restriction.puzzleHash(pending.puzzleHash()),
  );

  const eveInfo = new CatInfo(assetId, null, issuer.puzzleHash);
  const eveCoin = new Coin(issuer.coin.coinId(), eveInfo.puzzleHash(), 100n);
  clvm.spendStandardCoin(
    issuer.coin,
    issuer.pk,
    clvm.delegatedSpend([clvm.createCoin(eveInfo.puzzleHash(), 100n)]),
  );
  clvm.spendCats([
    new CatSpend(
      new Cat(eveCoin, null, eveInfo),
      clvm.standardSpend(
        issuer.pk,
        clvm.delegatedSpend([
          clvm.createCoin(
            pendingInfo.innerPuzzleHash(),
            100n,
            clvm.alloc([owner.puzzleHash]),
          ),
          clvm.runCatTail(null, tail, clvm.nil()),
        ]),
      ),
    ),
  ]);
  sim.spendCoins(clvm.coinSpends(), [issuer.sk]);

  const eve = new Cat(eveCoin, null, eveInfo);
  const pendingCat = new Cat(
    new Coin(eveCoin.coinId(), pendingInfo.puzzleHash(), 100n),
    eve.childLineageProof(),
    pendingInfo,
  );
  t.truthy(sim.coinState(pendingCat.coin.coinId()));

  // Anyone can spend the pending approval puzzle, but not without a VC authorizing it
  const [claimed] = clvm.spendCats([
    new CatSpend(
      pendingCat,
      clvm.spendPendingApproval(pending, eveCoin.coinId()),
    ),
  ]);
  const unauthorized = clvm.coinSpends();
  t.throws(() => sim.spendCoins(unauthorized, []));

  t.is(
    clvm.vcAuthorization(vc, VcProofs.fromFlags(["other"]), restriction),
    null,
  );
  t.truthy(clvm.vcAuthorization(vc, proofs, restriction));

  const authorizations = clvm.authorizeCrCatSpends(unauthorized, vc, proofs);
  t.deepEqual(authorizations.authorizedCoinIds, [pendingCat.coin.coinId()]);

  for (const spend of authorizations.coinSpends) {
    clvm.addCoinSpend(spend);
  }

  vc = clvm.spendVc(
    vc,
    clvm.standardSpend(
      owner.pk,
      clvm.delegatedSpend([
        clvm.createCoin(owner.puzzleHash, 1n, null),
        vc.standardMagicCondition(clvm),
        ...authorizations.vcConditions,
      ]),
    ),
  )!;
  sim.spendCoins(clvm.coinSpends(), [owner.sk]);

  // The owner now has the CR-CAT
  t.deepEqual(claimed.info.p2PuzzleHash, owner.puzzleHash);
  t.deepEqual(
    claimed.coin.puzzleHash,
    new CatInfo(assetId, null, owner.puzzleHash, restriction).puzzleHash(),
  );
  t.truthy(sim.coinState(claimed.coin.coinId()));

  // It can be spent with an authorization set directly on the spend
  const spend = new CatSpend(
    claimed,
    clvm.standardSpend(
      owner.pk,
      clvm.delegatedSpend([
        clvm.createCoin(owner.puzzleHash, 100n, clvm.alloc([owner.puzzleHash])),
      ]),
    ),
  );
  spend.vcAuthorization = clvm.vcAuthorization(vc, proofs, restriction);
  clvm.spendCats([spend]);
  clvm.spendVc(
    vc,
    clvm.standardSpend(
      owner.pk,
      clvm.delegatedSpend([
        clvm.createCoin(owner.puzzleHash, 1n, null),
        vc.standardMagicCondition(clvm),
        clvm.createPuzzleAnnouncement(
          vcAuthorizationMessage(claimed.coin.coinId()),
        ),
      ]),
    ),
  );
  sim.spendCoins(clvm.coinSpends(), [owner.sk]);
  t.truthy(sim.coinState(claimed.child(owner.puzzleHash, 100n).coin.coinId()));

  // Offers can describe the CR-CAT
  t.deepEqual(
    new CatAssetInfo(null, restriction).credentialRestriction?.puzzleHash(
      owner.puzzleHash,
    ),
    restriction.puzzleHash(owner.puzzleHash),
  );
});

test("rejects a credential restriction from another clvm", (t) => {
  const clvm = new Clvm();
  const other = new Clvm();
  other.alloc([1n, 2n, 3n, 4n, 5n, 6n, 7n, 8n]);

  const restriction = other.credentialRestrictionWithFlags(
    [new Uint8Array(32).fill(1)],
    ["kyc"],
  );

  t.throws(() => clvm.credentialRestrictionFlags(restriction));
});

function createDid(
  clvm: Clvm,
  parentCoinId: Uint8Array,
  pk: PublicKey,
): CreatedDid {
  const p2PuzzleHash = standardPuzzleHash(pk);
  const eveDid = clvm.createEveDid(parentCoinId, p2PuzzleHash);

  clvm.spendDid(
    eveDid.did,
    clvm.standardSpend(
      pk,
      clvm.delegatedSpend([
        clvm.createCoin(
          eveDid.did.info.innerPuzzleHash(),
          1n,
          clvm.alloc([p2PuzzleHash]),
        ),
      ]),
    ),
  );

  return new CreatedDid(
    eveDid.did.child(p2PuzzleHash, eveDid.did.info.metadata),
    eveDid.parentConditions,
  );
}
