import test from "ava";

import {
  blsMemberHash,
  Clvm,
  Coin,
  ConsensusConstants,
  customMemberHash,
  eip712HashToSign,
  eip712MemberHash,
  force1Of2Restriction,
  forceSingletonRecreationRestriction,
  k1MemberHash,
  K1Pair,
  K1SecretKey,
  K1Signature,
  MemberConfig,
  minimumFee,
  mOfNHash,
  passkeyMemberHash,
  preventVaultSideEffectsRestriction,
  r1MemberHash,
  R1Pair,
  sha256,
  Simulator,
  singletonMemberHash,
  Spend,
  spendBundleCost,
  timelockRestriction,
  treeHashPair,
  Vault,
  wrappedDelegatedPuzzleHash,
} from "../index.js";

test("bls key vault", (t) => {
  const sim = new Simulator();
  const clvm = new Clvm();

  const alice = sim.bls(0n);

  const config = new MemberConfig().withTopLevel(true);

  const [vault, coin] = mintVaultWithCoin(
    sim,
    clvm,
    blsMemberHash(config, alice.pk, false),
    1n,
  );

  const coinDelegatedSpend = clvm.delegatedSpend([clvm.reserveFee(1n)]);

  const delegatedSpend = clvm.delegatedSpend([
    clvm.createCoin(vault.info.custodyHash, vault.coin.amount, null),
    clvm.sendMessage(23, coinDelegatedSpend.puzzle.treeHash(), [
      clvm.alloc(coin.coinId()),
    ]),
  ]);

  const mips = clvm.mipsSpend(vault.coin, delegatedSpend);
  mips.blsMember(config, alice.pk, false);
  mips.spendVault(vault);

  const p2Spend = clvm.mipsSpend(coin, coinDelegatedSpend);
  p2Spend.singletonMember(
    config,
    vault.info.launcherId,
    false,
    vault.info.custodyHash,
    vault.coin.amount,
  );

  clvm.spendCoin(coin, p2Spend.spend(coin.puzzleHash));

  sim.spendCoins(clvm.coinSpends(), [alice.sk]);

  t.true(true);
});

test("single signer vault", (t) => {
  const sim = new Simulator();
  const clvm = new Clvm();

  const k1 = K1Pair.fromSeed(1n);

  const config = new MemberConfig().withTopLevel(true);

  const vault = mintVault(sim, clvm, k1MemberHash(config, k1.pk, false));

  const delegatedSpend = clvm.delegatedSpend([
    clvm.createCoin(vault.info.custodyHash, vault.coin.amount, null),
  ]);

  const signature = signK1(
    k1.sk,
    vault,
    delegatedSpend.puzzle.treeHash(),
    false,
  );

  const mips = clvm.mipsSpend(vault.coin, delegatedSpend);
  mips.k1Member(config, k1.pk, signature, false);
  mips.spendVault(vault);

  sim.spendCoins(clvm.coinSpends(), []);

  t.true(true);
});

test("eip712 member vault", (t) => {
  const sim = new Simulator();
  const clvm = new Clvm();

  const k1 = K1Pair.fromSeed(1n);
  const genesisChallenge = new Uint8Array(32).fill(1);

  const config = new MemberConfig().withTopLevel(true);

  const vault = mintVault(
    sim,
    clvm,
    eip712MemberHash(config, genesisChallenge, k1.pk),
  );

  const delegatedSpend = clvm.delegatedSpend([
    clvm.createCoin(vault.info.custodyHash, vault.coin.amount, null),
  ]);

  const signedHash = eip712HashToSign(
    genesisChallenge,
    vault.coin.coinId(),
    delegatedSpend.puzzle.treeHash(),
  );
  const signature = k1.sk.signPrehashed(signedHash);

  const mips = clvm.mipsSpend(vault.coin, delegatedSpend);
  mips.eip712Member(config, genesisChallenge, k1.pk, signedHash, signature);
  mips.spendVault(vault);

  sim.spendCoins(clvm.coinSpends(), []);

  t.true(true);
});

test("passkey member vault", (t) => {
  const sim = new Simulator();
  const clvm = new Clvm();

  const r1 = R1Pair.fromSeed(1n);

  const config = new MemberConfig().withTopLevel(true);

  const fastForward = false;

  const vault = mintVault(
    sim,
    clvm,
    passkeyMemberHash(config, r1.pk, fastForward),
  );

  const delegatedSpend = clvm.delegatedSpend([
    clvm.createCoin(vault.info.custodyHash, vault.coin.amount, null),
  ]);

  const challengeIndex = 23;
  const originalMessage = Buffer.from(
    sha256(
      Buffer.concat([
        Buffer.from(delegatedSpend.puzzle.treeHash()),
        fastForward ? vault.coin.puzzleHash : vault.coin.coinId(),
      ]),
    ),
  );

  const authenticatorData = Buffer.from(
    "49960de5880e8c687434170f6476605b8fe4aeb9a28632c7995cf3ba831d97630500000009",
    "hex",
  );
  const clientDataJSON = Buffer.from(
    `{"type":"webauthn.get","challenge":"${originalMessage.toString(
      "base64url",
    )}","origin":"http://localhost:3000","crossOrigin":false}`,
    "utf-8",
  );
  // Reproduce web browser passkey behavior
  const message = sha256(
    Buffer.concat([authenticatorData, sha256(clientDataJSON)]),
  );

  const signature = r1.sk.signPrehashed(message);

  const mips = clvm.mipsSpend(vault.coin, delegatedSpend);
  mips.passkeyMember(
    config,
    r1.pk,
    signature,
    authenticatorData,
    clientDataJSON,
    challengeIndex,
    fastForward,
  );
  mips.spendVault(vault);

  sim.spendCoins(clvm.coinSpends(), []);

  t.true(true);
});

test("single signer fast forward vault", (t) => {
  const sim = new Simulator();
  const clvm = new Clvm();

  const k1 = K1Pair.fromSeed(1n);

  const config = new MemberConfig().withTopLevel(true);

  const vault = mintVault(sim, clvm, k1MemberHash(config, k1.pk, true));

  const delegatedSpend = clvm.delegatedSpend([
    clvm.createCoin(vault.info.custodyHash, vault.coin.amount, null),
  ]);

  const signature = signK1(
    k1.sk,
    vault,
    delegatedSpend.puzzle.treeHash(),
    true,
  );

  const mips = clvm.mipsSpend(vault.coin, delegatedSpend);
  mips.k1Member(config, k1.pk, signature, true);
  mips.spendVault(vault);

  sim.spendCoins(clvm.coinSpends(), []);

  t.true(true);
});

test("1 of 2 vault (path 1)", (t) => {
  const sim = new Simulator();
  const clvm = new Clvm();

  const alice = K1Pair.fromSeed(1n);
  const bob = K1Pair.fromSeed(2n);

  const config = new MemberConfig();

  const aliceHash = k1MemberHash(config, alice.pk, false);
  const bobHash = k1MemberHash(config, bob.pk, false);

  const vault = mintVault(
    sim,
    clvm,
    mOfNHash(config.withTopLevel(true), 1, [aliceHash, bobHash]),
  );

  const delegatedSpend = clvm.delegatedSpend([
    clvm.createCoin(vault.info.custodyHash, vault.coin.amount, null),
  ]);

  const signature = signK1(
    alice.sk,
    vault,
    delegatedSpend.puzzle.treeHash(),
    false,
  );

  const mips = clvm.mipsSpend(vault.coin, delegatedSpend);
  mips.mOfN(config.withTopLevel(true), 1, [aliceHash, bobHash]);
  mips.k1Member(config, alice.pk, signature, false);
  mips.spendVault(vault);

  sim.spendCoins(clvm.coinSpends(), []);

  t.true(true);
});

test("1 of 2 vault (path 2)", (t) => {
  const sim = new Simulator();
  const clvm = new Clvm();

  const alice = K1Pair.fromSeed(1n);
  const bob = K1Pair.fromSeed(2n);

  const config = new MemberConfig();

  const aliceHash = k1MemberHash(config, alice.pk, false);
  const bobHash = k1MemberHash(config, bob.pk, false);

  const vault = mintVault(
    sim,
    clvm,
    mOfNHash(config.withTopLevel(true), 1, [aliceHash, bobHash]),
  );

  const delegatedSpend = clvm.delegatedSpend([
    clvm.createCoin(vault.info.custodyHash, vault.coin.amount, null),
  ]);

  const signature = signK1(
    bob.sk,
    vault,
    delegatedSpend.puzzle.treeHash(),
    false,
  );

  const mips = clvm.mipsSpend(vault.coin, delegatedSpend);
  mips.mOfN(config.withTopLevel(true), 1, [aliceHash, bobHash]);
  mips.k1Member(config, bob.pk, signature, false);
  mips.spendVault(vault);

  sim.spendCoins(clvm.coinSpends(), []);

  t.true(true);
});

test("2 of 2 vault", (t) => {
  const sim = new Simulator();
  const clvm = new Clvm();

  const alice = K1Pair.fromSeed(1n);
  const bob = K1Pair.fromSeed(2n);

  const config = new MemberConfig();

  const aliceHash = k1MemberHash(config, alice.pk, false);
  const bobHash = k1MemberHash(config, bob.pk, false);

  const vault = mintVault(
    sim,
    clvm,
    mOfNHash(config.withTopLevel(true), 2, [aliceHash, bobHash]),
  );

  const delegatedSpend = clvm.delegatedSpend([
    clvm.createCoin(vault.info.custodyHash, vault.coin.amount, null),
  ]);

  const aliceSignature = signK1(
    alice.sk,
    vault,
    delegatedSpend.puzzle.treeHash(),
    false,
  );
  const bobSignature = signK1(
    bob.sk,
    vault,
    delegatedSpend.puzzle.treeHash(),
    false,
  );

  const mips = clvm.mipsSpend(vault.coin, delegatedSpend);
  mips.mOfN(config.withTopLevel(true), 2, [aliceHash, bobHash]);
  mips.k1Member(config, alice.pk, aliceSignature, false);
  mips.k1Member(config, bob.pk, bobSignature, false);
  mips.spendVault(vault);

  sim.spendCoins(clvm.coinSpends(), []);

  t.true(true);
});

test("2 of 3 vault", (t) => {
  const sim = new Simulator();
  const clvm = new Clvm();

  const alice = K1Pair.fromSeed(1n);
  const bob = K1Pair.fromSeed(2n);
  const charlie = K1Pair.fromSeed(3n);

  const config = new MemberConfig();

  const aliceHash = k1MemberHash(config, alice.pk, false);
  const bobHash = k1MemberHash(config, bob.pk, false);
  const charlieHash = k1MemberHash(config, charlie.pk, false);

  const vault = mintVault(
    sim,
    clvm,
    mOfNHash(config.withTopLevel(true), 2, [aliceHash, bobHash, charlieHash]),
  );

  const delegatedSpend = clvm.delegatedSpend([
    clvm.createCoin(vault.info.custodyHash, vault.coin.amount, null),
  ]);

  const aliceSignature = signK1(
    alice.sk,
    vault,
    delegatedSpend.puzzle.treeHash(),
    false,
  );
  const bobSignature = signK1(
    bob.sk,
    vault,
    delegatedSpend.puzzle.treeHash(),
    false,
  );

  const mips = clvm.mipsSpend(vault.coin, delegatedSpend);
  mips.mOfN(config.withTopLevel(true), 2, [aliceHash, bobHash, charlieHash]);
  mips.k1Member(config, alice.pk, aliceSignature, false);
  mips.k1Member(config, bob.pk, bobSignature, false);
  mips.spendVault(vault);

  sim.spendCoins(clvm.coinSpends(), []);

  t.true(true);
});

test("fast forward paths vault", (t) => {
  const sim = new Simulator();
  const clvm = new Clvm();

  const alice = K1Pair.fromSeed(1n);
  const bob = K1Pair.fromSeed(2n);

  const config = new MemberConfig();

  const aliceRegularHash = k1MemberHash(config, alice.pk, false);
  const aliceFastForwardHash = k1MemberHash(config, alice.pk, true);
  const bobRegularHash = k1MemberHash(config, bob.pk, false);
  const bobFastForwardHash = k1MemberHash(config, bob.pk, true);

  const regularPathHash = mOfNHash(config, 1, [
    aliceRegularHash,
    bobRegularHash,
  ]);
  const fastForwardPathHash = mOfNHash(config, 1, [
    aliceFastForwardHash,
    bobFastForwardHash,
  ]);

  let vault = mintVault(
    sim,
    clvm,
    mOfNHash(config.withTopLevel(true), 1, [
      regularPathHash,
      fastForwardPathHash,
    ]),
  );

  for (const fastForward of [false, true, false, true]) {
    const delegatedSpend = clvm.delegatedSpend([
      clvm.createCoin(vault.info.custodyHash, vault.coin.amount, null),
    ]);

    const aliceSignature = signK1(
      alice.sk,
      vault,
      delegatedSpend.puzzle.treeHash(),
      fastForward,
    );

    const mips = clvm.mipsSpend(vault.coin, delegatedSpend);
    mips.mOfN(config.withTopLevel(true), 1, [
      regularPathHash,
      fastForwardPathHash,
    ]);
    mips.mOfN(
      config,
      1,
      fastForward
        ? [aliceFastForwardHash, bobFastForwardHash]
        : [aliceRegularHash, bobRegularHash],
    );
    mips.k1Member(config, alice.pk, aliceSignature, fastForward);
    mips.spendVault(vault);

    sim.spendCoins(clvm.coinSpends(), []);

    vault = vault.child(vault.info.custodyHash, vault.coin.amount);
  }

  t.true(true);
});

test("single signer recovery vault", (t) => {
  const sim = new Simulator();
  const clvm = new Clvm();

  const custodyKey = K1Pair.fromSeed(1n);
  const recoveryKey = K1Pair.fromSeed(2n);

  // Initial vault
  const config = new MemberConfig();

  const memberHash = k1MemberHash(config, custodyKey.pk, false);

  const timelock = timelockRestriction(1n);
  const recoveryRestrictions = [
    force1Of2Restriction(
      memberHash,
      0,
      treeHashPair(timelock.puzzleHash, clvm.nil().treeHash()),
      clvm.nil().treeHash(),
    ),
    ...preventVaultSideEffectsRestriction(),
    forceSingletonRecreationRestriction(),
  ];
  const initialRecoveryHash = k1MemberHash(
    config.withRestrictions(recoveryRestrictions),
    recoveryKey.pk,
    false,
  );

  let vault = mintVault(
    sim,
    clvm,
    mOfNHash(config.withTopLevel(true), 1, [memberHash, initialRecoveryHash]),
  );

  let delegatedSpend = clvm.delegatedSpend([
    clvm.createCoin(vault.info.custodyHash, vault.coin.amount, null),
  ]);

  let mips = clvm.mipsSpend(vault.coin, delegatedSpend);
  mips.mOfN(config.withTopLevel(true), 1, [memberHash, initialRecoveryHash]);
  mips.k1Member(
    config,
    custodyKey.pk,
    signK1(custodyKey.sk, vault, delegatedSpend.puzzle.treeHash(), false),
    false,
  );
  mips.spendVault(vault);

  sim.spendCoins(clvm.coinSpends(), []);

  // Initiate recovery
  const oldCustodyHash = vault.info.custodyHash;
  const recoveryDelegatedSpend = new Spend(clvm.nil(), clvm.nil());

  const recoveryFinishMemberSpend = clvm.delegatedSpend([
    clvm.createCoin(oldCustodyHash, vault.coin.amount, null),
    clvm.assertSecondsRelative(1n),
  ]);
  const recoveryFinishMemberHash = customMemberHash(
    config.withRestrictions([timelock]),
    recoveryFinishMemberSpend.puzzle.treeHash(),
  );

  const custodyHash = mOfNHash(config.withTopLevel(true), 1, [
    memberHash,
    recoveryFinishMemberHash,
  ]);

  delegatedSpend = clvm.delegatedSpend([
    clvm.createCoin(custodyHash, vault.coin.amount, null),
    clvm.assertMyAmount(vault.coin.amount),
  ]);

  vault = vault.child(vault.info.custodyHash, vault.coin.amount);
  mips = clvm.mipsSpend(vault.coin, delegatedSpend);

  mips.mOfN(config.withTopLevel(true), 1, [memberHash, initialRecoveryHash]);

  mips.k1Member(
    config.withRestrictions(recoveryRestrictions),
    recoveryKey.pk,
    signK1(
      recoveryKey.sk,
      vault,
      wrappedDelegatedPuzzleHash(
        recoveryRestrictions,
        delegatedSpend.puzzle.treeHash(),
      ),
      false,
    ),
    false,
  );

  mips.preventVaultSideEffects();
  mips.forceSingletonRecreation();

  mips.force1Of2RestrictedVariable(
    memberHash,
    0,
    treeHashPair(timelock.puzzleHash, clvm.nil().treeHash()),
    clvm.nil().treeHash(),
    recoveryFinishMemberSpend.puzzle.treeHash(),
  );

  mips.spendVault(vault);

  sim.spendCoins(clvm.coinSpends(), []);

  // Finish recovery
  vault = vault.child(custodyHash, vault.coin.amount);
  mips = clvm.mipsSpend(vault.coin, recoveryDelegatedSpend);
  mips.mOfN(config.withTopLevel(true), 1, [
    memberHash,
    recoveryFinishMemberHash,
  ]);
  mips.customMember(
    config.withRestrictions([timelock]),
    recoveryFinishMemberSpend,
  );
  mips.timelock(1n);
  mips.spendVault(vault);

  const recoverySpends = clvm.coinSpends();
  t.throws(() => sim.spendCoins(recoverySpends, []), {
    message: /AssertSecondsRelativeFailed/,
  });
  sim.createBlock();
  sim.spendCoins(recoverySpends, []);

  // Make sure the vault is spendable after recovery
  vault = vault.child(oldCustodyHash, vault.coin.amount);
  delegatedSpend = clvm.delegatedSpend([
    clvm.createCoin(vault.info.custodyHash, vault.coin.amount, null),
  ]);
  mips = clvm.mipsSpend(vault.coin, delegatedSpend);
  mips.mOfN(config.withTopLevel(true), 1, [memberHash, initialRecoveryHash]);
  mips.k1Member(
    config,
    custodyKey.pk,
    signK1(custodyKey.sk, vault, delegatedSpend.puzzle.treeHash(), false),
    false,
  );
  mips.spendVault(vault);

  sim.spendCoins(clvm.coinSpends(), []);

  t.true(true);
});

test("recovery initiation can melt a vault without singleton recreation restriction", (t) => {
  t.notThrows(() => initiateVaultRecovery(false, null));
});

test("singleton recreation restriction prevents recovery initiation from melting a vault", (t) => {
  t.throws(() => initiateVaultRecovery(true, null));
});

test("recovery initiation can change a vault amount without singleton recreation restriction", (t) => {
  t.notThrows(() => initiateVaultRecovery(false, 3n));
});

test("singleton recreation restriction prevents recovery initiation from changing a vault amount", (t) => {
  t.throws(() => initiateVaultRecovery(true, 3n));
});

test("recovery initiation succeeds with singleton recreation restriction", (t) => {
  t.notThrows(() => initiateVaultRecovery(true, 1n));
});

// A mainnet height before the 3.0 hard fork.
const HEIGHT = 9_500_000;

// The client data of a passkey signature, in the same format as the "passkey member vault" test.
function passkeySignature(
  sk: R1Pair["sk"],
  message: Uint8Array,
): {
  signature: ReturnType<R1Pair["sk"]["signPrehashed"]>;
  authenticatorData: Buffer;
  clientDataJSON: Buffer;
} {
  const authenticatorData = Buffer.from(
    "49960de5880e8c687434170f6476605b8fe4aeb9a28632c7995cf3ba831d97630500000009",
    "hex",
  );
  const clientDataJSON = Buffer.from(
    `{"type":"webauthn.get","challenge":"${Buffer.from(message).toString(
      "base64url",
    )}","origin":"http://localhost:3000","crossOrigin":false}`,
    "utf-8",
  );
  const signature = sk.signPrehashed(
    sha256(Buffer.concat([authenticatorData, sha256(clientDataJSON)])),
  );
  return { signature, authenticatorData, clientDataJSON };
}

for (const kind of ["r1", "passkey"] as const) {
  test(`vault dry run prices the signed spend (${kind})`, (t) => {
    const sim = new Simulator();
    const clvm = new Clvm();

    const r1 = R1Pair.fromSeed(1n);
    const config = new MemberConfig().withTopLevel(true);
    const memberHash =
      kind === "r1"
        ? r1MemberHash(config, r1.pk, false)
        : passkeyMemberHash(config, r1.pk, false);
    const vault = mintVault(sim, clvm, memberHash);

    const addMember = (
      mips: ReturnType<Clvm["mipsSpend"]>,
      message: Uint8Array,
    ) => {
      if (kind === "r1") {
        mips.r1Member(config, r1.pk, r1.sk.signPrehashed(message), false);
      } else {
        const { signature, authenticatorData, clientDataJSON } =
          passkeySignature(r1.sk, message);
        mips.passkeyMember(
          config,
          r1.pk,
          signature,
          authenticatorData,
          clientDataJSON,
          23,
          false,
        );
      }
    };

    // Before anyone signs, price the spend with a stand-in vault. The template's signature is a placeholder, and a
    // passkey's client data is copied from it, so it should be the same length as the real one.
    const template = clvm.mipsSpend(vault.coin, clvm.delegatedSpend([]));
    addMember(template, new Uint8Array(32));
    const dryRun = template.dryRun(vault);
    const standIn = dryRun.vault();

    dryRun.spend(
      clvm.delegatedSpend([
        clvm.createCoin(standIn.info.custodyHash, standIn.coin.amount, null),
      ]),
    );
    const estimatedCost = spendBundleCost(
      clvm.coinSpends(),
      ConsensusConstants.mainnet(),
      HEIGHT,
    );

    // The margin is in cost, so it's added to the cost before pricing, not to the fee.
    const margin = dryRun.costMargin();
    const fee = minimumFee(estimatedCost + margin);
    t.is(margin, kind === "r1" ? 0n : 32_000n);

    // The real spend, signed by the member.
    const delegatedSpend = clvm.delegatedSpend([
      clvm.createCoin(vault.info.custodyHash, vault.coin.amount, null),
    ]);
    const message = sha256(
      Uint8Array.from([
        ...delegatedSpend.puzzle.treeHash(),
        ...vault.coin.coinId(),
      ]),
    );
    const mips = clvm.mipsSpend(vault.coin, delegatedSpend);
    addMember(mips, message);
    mips.spendVault(vault);

    const coinSpends = clvm.coinSpends();
    const realCost = spendBundleCost(
      coinSpends,
      ConsensusConstants.mainnet(),
      HEIGHT,
    );

    if (kind === "r1") {
      t.is(realCost, estimatedCost);
    } else {
      const difference =
        realCost > estimatedCost
          ? realCost - estimatedCost
          : estimatedCost - realCost;
      t.true(difference <= margin);
    }
    t.true(fee >= minimumFee(realCost));

    sim.spendCoins(coinSpends, []);
  });
}

// The delegated spend of a controller that authorizes the controlled vault's delegated spend: it recreates the
// controller and sends the controlled vault's coin the delegated puzzle hash.
function controllerAuthorization(
  clvm: Clvm,
  controller: Vault,
  controlledCoin: Coin,
  delegatedPuzzleHash: Uint8Array,
): Spend {
  return clvm.delegatedSpend([
    clvm.createCoin(controller.info.custodyHash, controller.coin.amount, null),
    clvm.sendMessage(23, delegatedPuzzleHash, [
      clvm.alloc(controlledCoin.coinId()),
    ]),
  ]);
}

test("vault dry run prices a vault controlled by another vault", (t) => {
  const sim = new Simulator();
  const clvm = new Clvm();

  const r1 = R1Pair.fromSeed(1n);
  const config = new MemberConfig().withTopLevel(true);
  const controller = mintVault(sim, clvm, r1MemberHash(config, r1.pk, false));
  const vault = mintVault(
    sim,
    clvm,
    singletonMemberHash(config, controller.info.launcherId, false),
  );

  // Price the spend before the controller's member signs. The controlled vault's singleton member is pointed at the
  // controller's stand-in.
  const controllerTemplate = clvm.mipsSpend(
    controller.coin,
    clvm.delegatedSpend([]),
  );
  controllerTemplate.r1Member(
    config,
    r1.pk,
    r1.sk.signPrehashed(new Uint8Array(32)),
    false,
  );
  const controllerDryRun = controllerTemplate.dryRun(controller);

  const template = clvm.mipsSpend(vault.coin, clvm.delegatedSpend([]));
  template.singletonMember(
    config,
    controller.info.launcherId,
    false,
    controller.info.custodyHash,
    controller.coin.amount,
  );
  const dryRun = template.dryRunWithControllers(vault, [controllerDryRun]);

  // The controlled vault has no members that sign, so its stand-in has the same coin.
  t.deepEqual(dryRun.vault().coin.coinId(), vault.coin.coinId());

  const delegatedSpend = clvm.delegatedSpend([
    clvm.createCoin(vault.info.custodyHash, vault.coin.amount, null),
  ]);
  dryRun.spend(delegatedSpend);
  controllerDryRun.spend(
    controllerAuthorization(
      clvm,
      controllerDryRun.vault(),
      vault.coin,
      delegatedSpend.puzzle.treeHash(),
    ),
  );
  const estimatedCost = spendBundleCost(
    clvm.coinSpends(),
    ConsensusConstants.mainnet(),
    HEIGHT,
  );

  // The real spend, with the controller's member signing its authorization.
  const mips = clvm.mipsSpend(vault.coin, delegatedSpend);
  mips.singletonMember(
    config,
    controller.info.launcherId,
    false,
    controller.info.custodyHash,
    controller.coin.amount,
  );
  mips.spendVault(vault);

  const authorization = controllerAuthorization(
    clvm,
    controller,
    vault.coin,
    delegatedSpend.puzzle.treeHash(),
  );
  const controllerMips = clvm.mipsSpend(controller.coin, authorization);
  controllerMips.r1Member(
    config,
    r1.pk,
    r1.sk.signPrehashed(
      sha256(
        Uint8Array.from([
          ...authorization.puzzle.treeHash(),
          ...controller.coin.coinId(),
        ]),
      ),
    ),
    false,
  );
  controllerMips.spendVault(controller);

  const coinSpends = clvm.coinSpends();
  t.is(
    spendBundleCost(coinSpends, ConsensusConstants.mainnet(), HEIGHT),
    estimatedCost,
  );

  sim.spendCoins(coinSpends, []);
});

function initiateVaultRecovery(
  forceSingletonRecreation: boolean,
  childAmount: bigint | null,
): void {
  const sim = new Simulator();
  const clvm = new Clvm();

  const custodyKey = K1Pair.fromSeed(1n);
  const recoveryKey = K1Pair.fromSeed(2n);
  const config = new MemberConfig();
  const memberHash = k1MemberHash(config, custodyKey.pk, false);
  const timelock = timelockRestriction(1n);
  const recoveryRestrictions = [
    force1Of2Restriction(
      memberHash,
      0,
      treeHashPair(timelock.puzzleHash, clvm.nil().treeHash()),
      clvm.nil().treeHash(),
    ),
    ...preventVaultSideEffectsRestriction(),
    ...(forceSingletonRecreation
      ? [forceSingletonRecreationRestriction()]
      : []),
  ];
  const initialRecoveryHash = k1MemberHash(
    config.withRestrictions(recoveryRestrictions),
    recoveryKey.pk,
    false,
  );

  let vault = mintVault(
    sim,
    clvm,
    mOfNHash(config.withTopLevel(true), 1, [memberHash, initialRecoveryHash]),
  );
  const originalCustodyHash = vault.info.custodyHash;

  const initialDelegatedSpend = clvm.delegatedSpend([
    clvm.createCoin(originalCustodyHash, vault.coin.amount, null),
  ]);
  const initialMips = clvm.mipsSpend(vault.coin, initialDelegatedSpend);
  initialMips.mOfN(config.withTopLevel(true), 1, [
    memberHash,
    initialRecoveryHash,
  ]);
  initialMips.k1Member(
    config,
    custodyKey.pk,
    signK1(
      custodyKey.sk,
      vault,
      initialDelegatedSpend.puzzle.treeHash(),
      false,
    ),
    false,
  );
  initialMips.spendVault(vault);
  sim.spendCoins(clvm.coinSpends(), []);
  vault = vault.child(originalCustodyHash, vault.coin.amount);

  const recoveryFinishMemberSpend = clvm.delegatedSpend([
    clvm.createCoin(originalCustodyHash, vault.coin.amount, null),
    clvm.assertSecondsRelative(1n),
  ]);
  const recoveryFinishMemberHash = customMemberHash(
    config.withRestrictions([timelock]),
    recoveryFinishMemberSpend.puzzle.treeHash(),
  );
  const custodyHash = mOfNHash(config.withTopLevel(true), 1, [
    memberHash,
    recoveryFinishMemberHash,
  ]);
  const delegatedSpend = clvm.delegatedSpend([
    ...(childAmount === null
      ? // Use the expected custody hash so force1Of2 allows the singleton melt amount.
        [clvm.alloc([51, custodyHash, -113])]
      : [clvm.createCoin(custodyHash, childAmount, null)]),
    clvm.assertMyAmount(vault.coin.amount),
  ]);

  const mips = clvm.mipsSpend(vault.coin, delegatedSpend);
  mips.mOfN(config.withTopLevel(true), 1, [memberHash, initialRecoveryHash]);
  mips.k1Member(
    config.withRestrictions(recoveryRestrictions),
    recoveryKey.pk,
    signK1(
      recoveryKey.sk,
      vault,
      wrappedDelegatedPuzzleHash(
        recoveryRestrictions,
        delegatedSpend.puzzle.treeHash(),
      ),
      false,
    ),
    false,
  );
  mips.preventVaultSideEffects();
  if (forceSingletonRecreation) {
    mips.forceSingletonRecreation();
  }
  mips.force1Of2RestrictedVariable(
    memberHash,
    0,
    treeHashPair(timelock.puzzleHash, clvm.nil().treeHash()),
    clvm.nil().treeHash(),
    recoveryFinishMemberSpend.puzzle.treeHash(),
  );
  mips.spendVault(vault);

  const additionalAmount = (childAmount ?? 0n) - vault.coin.amount;
  if (additionalAmount > 0n) {
    const funder = sim.bls(additionalAmount);
    clvm.spendCoin(
      funder.coin,
      clvm.standardSpend(funder.pk, clvm.delegatedSpend([])),
    );
    sim.spendCoins(clvm.coinSpends(), [funder.sk]);
  } else {
    sim.spendCoins(clvm.coinSpends(), []);
  }
}

function mintVault(sim: Simulator, clvm: Clvm, custodyHash: Uint8Array): Vault {
  const p2 = sim.bls(1n);

  const { vault, parentConditions } = clvm.mintVault(
    p2.coin.coinId(),
    custodyHash,
    clvm.nil(),
  );

  const spend = clvm.standardSpend(
    p2.pk,
    clvm.delegatedSpend(parentConditions),
  );

  clvm.spendCoin(p2.coin, spend);

  sim.spendCoins(clvm.coinSpends(), [p2.sk]);

  return vault;
}

test("non-vault MIPS spend", (t) => {
  const sim = new Simulator();
  const clvm = new Clvm();

  const p2 = sim.bls(1n);

  const config = new MemberConfig().withTopLevel(true);
  const puzzleHash = blsMemberHash(config, p2.pk, false);

  const spend1 = clvm.standardSpend(
    p2.pk,
    clvm.delegatedSpend([clvm.createCoin(puzzleHash, 1n, null)]),
  );

  const coin: Coin = new Coin(p2.coin.coinId(), puzzleHash, 1n);

  const mipsSpend = clvm.mipsSpend(
    coin,
    clvm.delegatedSpend([clvm.createCoin(puzzleHash, 1n, null)]),
  );

  mipsSpend.blsMember(config, p2.pk, false);
  const spend2 = mipsSpend.spend(puzzleHash);

  clvm.spendCoin(p2.coin, spend1);
  clvm.spendCoin(coin, spend2);

  sim.spendCoins(clvm.coinSpends(), [p2.sk]);

  t.true(true);
});

function mintVaultWithCoin(
  sim: Simulator,
  clvm: Clvm,
  custodyHash: Uint8Array,
  amount: bigint,
): [Vault, Coin] {
  const p2 = sim.bls(amount + 1n);

  const { vault, parentConditions } = clvm.mintVault(
    p2.coin.coinId(),
    custodyHash,
    clvm.nil(),
  );

  const p2PuzzleHash = singletonMemberHash(
    new MemberConfig().withTopLevel(true),
    vault.info.launcherId,
    false,
  );

  const spend = clvm.standardSpend(
    p2.pk,
    clvm.delegatedSpend([
      ...parentConditions,
      clvm.createCoin(
        p2PuzzleHash,
        amount,
        clvm.alloc([vault.info.launcherId]),
      ),
    ]),
  );

  clvm.spendCoin(p2.coin, spend);

  sim.spendCoins(clvm.coinSpends(), [p2.sk]);

  return [vault, new Coin(p2.coin.coinId(), p2PuzzleHash, amount)];
}

function signK1(
  sk: K1SecretKey,
  vault: Vault,
  delegatedPuzzleHash: Uint8Array,
  fastForward: boolean,
): K1Signature {
  return sk.signPrehashed(
    sha256(
      Uint8Array.from([
        ...delegatedPuzzleHash,
        ...(fastForward ? vault.coin.puzzleHash : vault.coin.coinId()),
      ]),
    ),
  );
}
