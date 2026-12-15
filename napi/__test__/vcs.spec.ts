import test from "ava";

import {
  Clvm,
  Constants,
  CreatedDid,
  PublicKey,
  Simulator,
  Vc,
  standardPuzzleHash,
  vcEvePuzzleHash,
  vcPuzzleHash,
} from "../index.js";

test("launches a vc, updates its proofs, and revokes it", (t) => {
  const sim = new Simulator();
  const clvm = new Clvm();

  const provider = sim.bls(1n);
  const owner = sim.bls(1n);

  // Create the DID that provides the proofs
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

  // Launch the VC
  const { vc, parentConditions } = clvm.mintVc(
    owner.coin.coinId(),
    did.info.launcherId,
    owner.puzzleHash,
    clvm.alloc([owner.puzzleHash]),
  );

  clvm.spendStandardCoin(
    owner.coin,
    owner.pk,
    clvm.delegatedSpend(parentConditions),
  );

  const launchSpends = clvm.coinSpends();
  sim.spendCoins(launchSpends, [provider.sk, owner.sk]);

  t.deepEqual(vc.info.proofProvider, did.info.launcherId);
  t.is(vc.info.proofHash, null);
  t.deepEqual(vc.coin.puzzleHash, vc.info.puzzleHash());
  t.truthy(sim.coinState(vc.coin.coinId()));

  // The eve VC is parsed from its spend
  const eveSpend = launchSpends.find(
    (spend) =>
      Buffer.from(spend.coin.coinId()).toString("hex") ===
      Buffer.from(vc.coin.parentCoinInfo).toString("hex"),
  )!;
  t.deepEqual(eveSpend.coin.puzzleHash, vcEvePuzzleHash(vc.info.launcherId));
  const evePuzzle = clvm.deserialize(eveSpend.puzzleReveal).puzzle();
  t.true(evePuzzle.isVc());
  t.is(evePuzzle.parseVcInfo(), null);
  const parsed = evePuzzle.parseChildVc(
    eveSpend.coin,
    clvm.deserialize(eveSpend.solution),
  );
  t.deepEqual(parsed?.coin.coinId(), vc.coin.coinId());

  // The provider DID approves new proofs with an announcement
  const proofHash = clvm.alloc([["test", "1"]]).treeHash();
  const providerInnerPuzzleHash = did.info.innerPuzzleHash();

  const newVc = clvm.spendVc(
    vc,
    clvm.standardSpend(
      owner.pk,
      clvm.delegatedSpend([
        clvm.createCoin(owner.puzzleHash, 1n, null),
        vc.newProofsMagicCondition(clvm, proofHash, providerInnerPuzzleHash),
      ]),
    ),
  );

  // Without the announcement, the spend fails
  const vcSpends = clvm.coinSpends();
  t.throws(() => sim.spendCoins(vcSpends, [owner.sk]));

  for (const spend of vcSpends) {
    clvm.addCoinSpend(spend);
  }

  clvm.spendDid(
    did,
    clvm.standardSpend(
      provider.pk,
      clvm.delegatedSpend([
        clvm.createCoin(did.info.innerPuzzleHash(), 1n, null),
        clvm.createPuzzleAnnouncement(vc.newProofsAnnouncement(proofHash)),
      ]),
    ),
  );

  sim.spendCoins(clvm.coinSpends(), [provider.sk, owner.sk]);

  t.truthy(newVc);
  t.deepEqual(newVc!.info.proofHash, proofHash);
  t.truthy(sim.coinState(newVc!.coin.coinId()));

  // The VC's puzzle hash can be calculated the way CR-CATs do
  t.deepEqual(
    vcPuzzleHash(
      newVc!.info.launcherId,
      newVc!.info.proofProvider,
      newVc!.info.proofHash,
      newVc!.credentialInnerPuzzleHash(),
    ),
    newVc!.coin.puzzleHash,
  );

  // The child can be parsed from the parent spend
  const vcSpend = sim.coinSpend(vc.coin.coinId())!;
  const vcPuzzle = clvm.deserialize(vcSpend.puzzleReveal).puzzle();
  t.true(vcPuzzle.isVc());
  t.deepEqual(vcPuzzle.parseVcInfo()?.puzzleHash(), vc.info.puzzleHash());
  const child = vcPuzzle.parseChildVc(
    vcSpend.coin,
    clvm.deserialize(vcSpend.solution),
  );
  t.deepEqual(child?.coin.coinId(), newVc!.coin.coinId());
  t.deepEqual(child?.info.proofHash, proofHash);

  // The owner can revoke the VC
  const revoked = clvm.spendVc(
    newVc!,
    clvm.standardSpend(
      owner.pk,
      clvm.delegatedSpend([
        clvm.createCoin(owner.puzzleHash, 1n, null),
        newVc!.revokeMagicCondition(clvm),
      ]),
    ),
  );
  t.is(revoked, null);
  sim.spendCoins(clvm.coinSpends(), [owner.sk]);
  t.is(sim.coinState(newVc!.coin.coinId())?.spentHeight != null, true);

  t.is(Constants.exigentMetadataLayerHash().length, 32);
  t.is(Constants.guaranteedNilTransferProgramHash().length, 32);
});

test("lets the provider revoke a vc", (t) => {
  const sim = new Simulator();
  const clvm = new Clvm();

  const provider = sim.bls(1n);
  const owner = sim.bls(1n);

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

  const { vc, parentConditions } = clvm.mintVc(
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

  sim.spendCoins(clvm.coinSpends(), [provider.sk, owner.sk]);

  const announcement = vc.activateBackdoor(
    clvm,
    did.info.innerPuzzleHash(),
    null,
  );
  t.deepEqual(announcement, vc.backdoorAnnouncement());

  clvm.spendDid(
    did,
    clvm.standardSpend(
      provider.pk,
      clvm.delegatedSpend([
        clvm.createCoin(did.info.innerPuzzleHash(), 1n, null),
        clvm.createPuzzleAnnouncement(announcement),
      ]),
    ),
  );

  sim.spendCoins(clvm.coinSpends(), [provider.sk]);

  const vcSpend = sim.coinSpend(vc.coin.coinId())!;
  const child = clvm
    .deserialize(vcSpend.puzzleReveal)
    .puzzle()
    .parseChildVc(vcSpend.coin, clvm.deserialize(vcSpend.solution));
  t.is(child, null);
});

test("round trips vc fields", (t) => {
  const clvm = new Clvm();
  const sim = new Simulator();
  const owner = sim.bls(1n);

  const { vc } = clvm.mintVc(
    owner.coin.coinId(),
    new Uint8Array(32).fill(3),
    owner.puzzleHash,
    null,
  );

  const copy = new Vc(vc.coin, vc.proof, vc.covenantProof, vc.info);
  t.deepEqual(copy.info.puzzleHash(), vc.info.puzzleHash());
  t.deepEqual(copy.childProof().parentAmount, 1n);
  t.is(copy.childCovenantProof().parentMetadataHash?.length, 32);
  t.deepEqual(
    copy.child(owner.puzzleHash, null, 1n).coin.parentCoinInfo,
    vc.coin.coinId(),
  );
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
