import test from "ava";

import {
  AssetInfo,
  BagAsset,
  BagFormat,
  BagPayment,
  blsMemberHash,
  calculateVaultCoinMessage,
  calculateVaultPuzzleMessage,
  calculateVaultStartRecoveryMessage,
  ClearSigningLimits,
  ControlledVaultRecovery,
  verifyLegacyVaultRecoveryStart,
  ClearSigningOptions,
  Clvm,
  Coin,
  CoinSpend,
  Constants,
  customMemberHash,
  force1Of2Restriction,
  forceSingletonRecreationRestriction,
  fromHex,
  k1MemberHash,
  K1Pair,
  MemberConfig,
  MipsSpend,
  mOfNHash,
  P2ConditionsOrSingleton,
  P2ConditionsOrSingletonVersion,
  NotarizedPayment,
  Offer,
  parseVaultTransaction,
  parseVaultTransactionWithOptions,
  passkeyMemberHash,
  Payment,
  preventVaultSideEffectsRestriction,
  r1MemberHash,
  R1Pair,
  RequestedPayments,
  Reveals,
  SecureTheBag,
  sha256,
  Signature,
  Simulator,
  singletonMemberHash,
  Spend,
  SpendBundle,
  timelockRestriction,
  treeHashPair,
  Vault,
  VaultInfo,
  vaultControllerEnvelope,
  vaultMessageEnvelope,
  VaultMessageProof,
  vaultRecoveryDelegatedPuzzleHash,
  VaultVersion,
  verifyControlledVaultSignedMessage,
  verifyVaultSignedMessage,
} from "../index.js";

// The simulator validates signatures against testnet11's AGG_SIG_ME additional data.
const GENESIS_CHALLENGE = fromHex(
  "37a90eb5185a9c4439a91ddc98bbadce7b4feba060d50116a067de66bf236615",
);

test("parses a vault transaction and signs the coin message", (t) => {
  const sim = new Simulator();
  const clvm = new Clvm();

  const alice = sim.bls(0n);
  const bob = sim.bls(0n);

  const config = new MemberConfig().withTopLevel(true);

  const [vault, coin] = mintVaultWithCoin(
    sim,
    clvm,
    blsMemberHash(config, alice.pk, false),
    1000n,
  );

  const coinDelegatedSpend = clvm.delegatedSpend([
    clvm.createCoin(bob.puzzleHash, 900n, null),
    clvm.reserveFee(100n),
  ]);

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

  const coinSpends = clvm.coinSpends();

  const tx = parseVaultTransaction(
    clvm,
    Reveals.fromCoinSpends(clvm, coinSpends),
    vault.info.launcherId,
    delegatedSpend,
  );

  t.deepEqual(tx.vaultChild?.custodyHash, vault.info.custodyHash);
  t.is(tx.vaultChild?.amount, vault.coin.amount);
  t.is(tx.dropCoins.length, 0);
  t.is(tx.reservedFee, 100n);
  t.deepEqual(tx.p2PuzzleHashes, [coin.puzzleHash]);
  t.deepEqual(tx.delegatedPuzzleHash, delegatedSpend.puzzle.treeHash());

  t.is(tx.spends.length, 1);
  const [spend] = tx.spends;
  t.deepEqual(spend.asset.asXch()?.coinId(), coin.coinId());
  t.is(spend.clawback, null);
  t.false(spend.revoked);

  const custody = spend.custody.asP2Singleton();
  t.truthy(custody);
  t.deepEqual(custody?.launcherId, vault.info.launcherId);
  t.is(custody?.nonce, 0n);
  t.deepEqual(custody?.p2PuzzleHash, coin.puzzleHash);
  t.is(custody?.conditions.length, 2);

  t.is(spend.children.length, 1);
  const [child] = spend.children;
  t.is(child.asset.coin().amount, 900n);
  t.deepEqual(child.memos.p2PuzzleHash, bob.puzzleHash);
  t.true(child.transferType.isSent());

  t.is(tx.assetFlows.length, 1);
  const [flow] = tx.assetFlows;
  t.true(flow.asset.isXch());
  t.is(flow.inputAmount, 1000n);
  t.is(flow.outputAmount, 900n);

  // The coin message is what a BLS member signs, since AGG_SIG_ME appends the coin id and genesis challenge.
  const message = calculateVaultCoinMessage(
    tx.delegatedPuzzleHash,
    vault.coin.coinId(),
    GENESIS_CHALLENGE,
  );

  t.notThrows(() =>
    sim.newTransaction(new SpendBundle(coinSpends, alice.sk.sign(message))),
  );
});

// A received payment is only bound to the transaction if its nonce commits to a coin that the transaction spends,
// which is how offers are notarized. Otherwise, one payment could satisfy another offer with the same nonce.
for (const [name, bound] of [
  ["offered coins", true],
  ["unrelated", false],
] as const) {
  test(`reports whether a received payment's nonce is bound (${name})`, (t) => {
    const sim = new Simulator();
    const clvm = new Clvm();

    const alice = sim.bls(0n);
    const config = new MemberConfig().withTopLevel(true);

    const [vault, coin] = mintVaultWithCoin(
      sim,
      clvm,
      blsMemberHash(config, alice.pk, false),
      1000n,
    );

    const nonce = bound ? Offer.nonce([coin.coinId()]) : new Uint8Array(32);
    const notarizedPayment = new NotarizedPayment(nonce, [
      new Payment(coin.puzzleHash, 500n, clvm.nil()),
    ]);
    const requestedPayments = new RequestedPayments(clvm);
    requestedPayments.addXch(notarizedPayment);

    // The vault offers its coin, and asserts that the payment is made in return
    const coinDelegatedSpend = clvm.delegatedSpend([
      clvm.createCoin(Constants.settlementPaymentHash(), 1000n, null),
    ]);

    const delegatedSpend = clvm.delegatedSpend([
      clvm.createCoin(vault.info.custodyHash, vault.coin.amount, null),
      clvm.sendMessage(23, coinDelegatedSpend.puzzle.treeHash(), [
        clvm.alloc(coin.coinId()),
      ]),
      ...requestedPayments.assertions(new AssetInfo(clvm)),
    ]);

    const p2Spend = clvm.mipsSpend(coin, coinDelegatedSpend);
    p2Spend.singletonMember(
      config,
      vault.info.launcherId,
      false,
      vault.info.custodyHash,
      vault.coin.amount,
    );
    clvm.spendCoin(coin, p2Spend.spend(coin.puzzleHash));

    // The requested payment is revealed by a settlement spend
    const settlementSpend = clvm.settlementSpend([notarizedPayment]);
    const coinSpends = [
      ...clvm.coinSpends(),
      new CoinSpend(
        new Coin(new Uint8Array(32), Constants.settlementPaymentHash(), 500n),
        settlementSpend.puzzle.serialize(),
        settlementSpend.solution.serialize(),
      ),
    ];

    const tx = parseVaultTransaction(
      clvm,
      Reveals.fromCoinSpends(clvm, coinSpends),
      vault.info.launcherId,
      delegatedSpend,
    );

    t.is(tx.receivedPayments.length, 1);
    const [payment] = tx.receivedPayments;
    t.deepEqual(payment.nonce, Buffer.from(nonce));
    t.is(payment.payment.amount, 500n);
    t.is(payment.nonceBound, bound);
    t.is(payment.royaltyBasisPoints, null);
  });
}

test("limits what can be revealed and how much parsing can cost", (t) => {
  const sim = new Simulator();
  const clvm = new Clvm();

  const alice = sim.bls(0n);
  const config = new MemberConfig().withTopLevel(true);

  const [vault, coin] = mintVaultWithCoin(
    sim,
    clvm,
    blsMemberHash(config, alice.pk, false),
    1000n,
  );

  const coinDelegatedSpend = clvm.delegatedSpend([
    clvm.createCoin(alice.puzzleHash, 1000n, null),
  ]);
  const delegatedSpend = clvm.delegatedSpend([
    clvm.createCoin(vault.info.custodyHash, vault.coin.amount, null),
    clvm.sendMessage(23, coinDelegatedSpend.puzzle.treeHash(), [
      clvm.alloc(coin.coinId()),
    ]),
  ]);

  const p2Spend = clvm.mipsSpend(coin, coinDelegatedSpend);
  p2Spend.singletonMember(
    config,
    vault.info.launcherId,
    false,
    vault.info.custodyHash,
    vault.coin.amount,
  );
  clvm.spendCoin(coin, p2Spend.spend(coin.puzzleHash));
  const coinSpends = clvm.coinSpends();

  const defaults = ClearSigningLimits.defaults();
  t.is(defaults.maxCost, 1_000_000_000n);
  t.is(defaults.maxReveals, 5000n);
  t.is(defaults.maxRevealBytes, 2n * 1024n * 1024n);
  t.is(new Reveals(clvm).limits().maxCost, defaults.maxCost);

  const limits = (
    maxCost = defaults.maxCost,
    maxReveals = defaults.maxReveals,
    maxRevealBytes = defaults.maxRevealBytes,
  ) => new ClearSigningLimits(maxCost, maxReveals, maxRevealBytes);

  const parse = (reveals: Reveals) =>
    parseVaultTransaction(clvm, reveals, vault.info.launcherId, delegatedSpend);

  const reveals = Reveals.fromCoinSpendsWithLimits(clvm, coinSpends, limits());
  t.is(reveals.limits().maxReveals, defaults.maxReveals);
  t.is(parse(reveals).spends.length, 1);

  t.throws(
    () =>
      Reveals.fromCoinSpendsWithLimits(
        clvm,
        coinSpends,
        limits(undefined, BigInt(coinSpends.length - 1)),
      ),
    { message: /too many spends were revealed/ },
  );

  const tooSmall = Reveals.withLimits(clvm, limits(undefined, undefined, 1n));
  t.throws(() => tooSmall.revealCoinSpend(coinSpends[0]), {
    message: /spends revealed for clear signing are too large/,
  });

  t.throws(
    () => parse(Reveals.fromCoinSpendsWithLimits(clvm, coinSpends, limits(0n))),
    { message: /cost budget for parsing untrusted spends was exceeded/ },
  );

  // A budget that isn't zero still runs out before the spends are parsed.
  t.throws(
    () =>
      parse(Reveals.fromCoinSpendsWithLimits(clvm, coinSpends, limits(1000n))),
    { message: /cost budget for parsing untrusted spends was exceeded/ },
  );
});

test("parses a vault transaction funding a secure the bag", (t) => {
  const sim = new Simulator();
  const clvm = new Clvm();

  const alice = sim.bls(0n);
  const bob = sim.bls(0n);
  const carol = sim.bls(0n);

  const config = new MemberConfig().withTopLevel(true);

  const [vault, coin] = mintVaultWithCoin(
    sim,
    clvm,
    blsMemberHash(config, alice.pk, false),
    1000n,
  );

  const bag = new SecureTheBag(BagFormat.legacy(null, true), BagAsset.xch(), [
    new BagPayment(bob.puzzleHash, 600n),
    new BagPayment(carol.puzzleHash, 300n),
    new BagPayment(coin.puzzleHash, 100n),
  ]);

  const coinDelegatedSpend = clvm.delegatedSpend([
    clvm.createCoin(bag.rootHash(), bag.totalAmount(), null),
  ]);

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

  const reveals = Reveals.fromCoinSpends(clvm, clvm.coinSpends());
  reveals.revealBag(bag);

  const tx = parseVaultTransaction(
    clvm,
    reveals,
    vault.info.launcherId,
    delegatedSpend,
  );

  t.is(tx.spends.length, 1);
  const [child] = tx.spends[0].children;
  t.deepEqual(child.memos.p2PuzzleHash, bag.rootHash());
  t.false(child.transferType.isSent());

  const info = child.transferType.asSecureTheBag();
  t.truthy(info);
  t.true(info?.format.toLegacy()?.sorted);
  t.deepEqual(
    info?.payments.map((payment) => payment.payment.puzzleHash),
    bag.payments().map((payment) => payment.puzzleHash),
  );
  t.true(info?.payments.every((payment) => payment.transferType.isSent()));

  // The payment back to the vault can be told apart from the others
  const ours = info?.payments.filter((payment) =>
    tx.p2PuzzleHashes.some(
      (puzzleHash) =>
        Buffer.compare(puzzleHash, payment.payment.puzzleHash) === 0,
    ),
  );
  t.is(ours?.length, 1);
  t.is(ours?.[0].payment.amount, 100n);

  const [flow] = tx.assetFlows;
  t.is(flow.outputAmount, 1000n);
  t.is(flow.unaccountedAmount, 0n);
});

test("signs the vault puzzle message for fast forward members", (t) => {
  const sim = new Simulator();
  const clvm = new Clvm();

  const k1 = K1Pair.fromSeed(1n);

  const config = new MemberConfig().withTopLevel(true);

  const vault = mintVault(sim, clvm, k1MemberHash(config, k1.pk, true));

  const delegatedSpend = clvm.delegatedSpend([
    clvm.createCoin(vault.info.custodyHash, vault.coin.amount, null),
  ]);

  const message = calculateVaultPuzzleMessage(
    delegatedSpend.puzzle.treeHash(),
    vault.coin.puzzleHash,
  );

  const mips = clvm.mipsSpend(vault.coin, delegatedSpend);
  mips.k1Member(config, k1.pk, k1.sk.signPrehashed(sha256(message)), true);
  mips.spendVault(vault);

  t.notThrows(() => sim.spendCoins(clvm.coinSpends(), []));
});

for (const [name, version] of [
  ["legacy", VaultVersion.Legacy],
  ["force singleton recreation", VaultVersion.ForceSingletonRecreation],
] as const) {
  test(`signs the start recovery coin message (${name})`, (t) => {
    const sim = new Simulator();
    const clvm = new Clvm();
    const recoveryKey = sim.bls(0n);

    const recovery = startRecovery(
      sim,
      clvm,
      version,
      (config) => blsMemberHash(config, recoveryKey.pk, false),
      (mips, config) => mips.blsMember(config, recoveryKey.pk, false),
    );

    const message = calculateVaultStartRecoveryMessage(
      recovery.delegatedPuzzleHash,
      recovery.leftSideSubtreeHash,
      recovery.recoveryTimelock,
      recovery.vault.coin.coinId(),
      GENESIS_CHALLENGE,
      version,
    );

    t.notThrows(() =>
      sim.newTransaction(
        new SpendBundle(clvm.coinSpends(), recoveryKey.sk.sign(message)),
      ),
    );
  });

  test(`signs the start recovery puzzle message (${name})`, (t) => {
    const sim = new Simulator();
    const clvm = new Clvm();
    const recoveryKey = K1Pair.fromSeed(2n);

    startRecovery(
      sim,
      clvm,
      version,
      (config) => k1MemberHash(config, recoveryKey.pk, true),
      (mips, config, recovery) => {
        const message = calculateVaultPuzzleMessage(
          vaultRecoveryDelegatedPuzzleHash(
            recovery.delegatedPuzzleHash,
            recovery.leftSideSubtreeHash,
            recovery.recoveryTimelock,
            version,
          ),
          recovery.vault.coin.puzzleHash,
        );

        mips.k1Member(
          config,
          recoveryKey.pk,
          recoveryKey.sk.signPrehashed(sha256(message)),
          true,
        );
      },
    );

    t.notThrows(() => sim.spendCoins(clvm.coinSpends(), []));
  });
}

test("legacy start recovery message is rejected for force singleton recreation vaults", (t) => {
  const sim = new Simulator();
  const clvm = new Clvm();
  const recoveryKey = sim.bls(0n);

  const recovery = startRecovery(
    sim,
    clvm,
    VaultVersion.ForceSingletonRecreation,
    (config) => blsMemberHash(config, recoveryKey.pk, false),
    (mips, config) => mips.blsMember(config, recoveryKey.pk, false),
  );

  const message = calculateVaultStartRecoveryMessage(
    recovery.delegatedPuzzleHash,
    recovery.leftSideSubtreeHash,
    recovery.recoveryTimelock,
    recovery.vault.coin.coinId(),
    GENESIS_CHALLENGE,
    VaultVersion.Legacy,
  );

  t.throws(() =>
    sim.newTransaction(
      new SpendBundle(clvm.coinSpends(), recoveryKey.sk.sign(message)),
    ),
  );
});

test("start recovery messages differ by vault version", (t) => {
  const args = [
    new Uint8Array(32).fill(1),
    new Uint8Array(32).fill(2),
    1n,
    new Uint8Array(32).fill(3),
    GENESIS_CHALLENGE,
  ] as const;

  t.notDeepEqual(
    calculateVaultStartRecoveryMessage(...args, VaultVersion.Legacy),
    calculateVaultStartRecoveryMessage(
      ...args,
      VaultVersion.ForceSingletonRecreation,
    ),
  );
});

test("legacy recovery preserves three mojos and loses two only at finish", (t) => {
  const sim = new Simulator();
  const clvm = new Clvm();
  const key = sim.bls(0n);
  const version = VaultVersion.Legacy;
  const recovery = startRecovery(
    sim,
    clvm,
    version,
    (config) => blsMemberHash(config, key.pk, false),
    (mips, config) => mips.blsMember(config, key.pk, false),
    3n,
  );
  const { vault, custodyHash, leftSideSubtreeHash, recoveryTimelock } = recovery;
  const message = calculateVaultStartRecoveryMessage(
    recovery.delegatedPuzzleHash,
    leftSideSubtreeHash,
    recoveryTimelock,
    vault.coin.coinId(),
    GENESIS_CHALLENGE,
    version,
  );
  const verify = (msg: Uint8Array) =>
    verifyLegacyVaultRecoveryStart(
      recovery.delegatedSpend.puzzle,
      vault.info,
      vault.coin,
      custodyHash,
      new ControlledVaultRecovery(leftSideSubtreeHash, recoveryTimelock, version),
      msg,
      GENESIS_CHALLENGE,
    );
  t.throws(() => verify(message.subarray(0, 32)));
  const finishFee = verify(message);
  t.is(finishFee, 2n);

  sim.newTransaction(new SpendBundle(clvm.coinSpends(), key.sk.sign(message)));
  const child = vault.child(custodyHash, 3n);
  t.is(sim.coinState(child.coin.coinId())?.coin.amount, 3n);
  sim.passTime(recoveryTimelock * 2n);
  const config = new MemberConfig();
  const finish = clvm.mipsSpend(child.coin, new Spend(clvm.nil(), clvm.nil()));
  finish.mOfN(config.withTopLevel(true), 1, [
    leftSideSubtreeHash,
    recovery.recoveryFinishMemberHash,
  ]);
  finish.customMember(
    config.withRestrictions([timelockRestriction(recoveryTimelock)]),
    recovery.recoveryFinishMemberSpend,
  );
  finish.timelock(recoveryTimelock);
  finish.spendVault(child);
  sim.spendCoins(clvm.coinSpends(), []);
  const outputs = sim.children(child.coin.coinId());
  t.is(outputs.length, 1);
  t.deepEqual(outputs[0].coin.puzzleHash, vault.coin.puzzleHash);
  t.is(outputs[0].coin.amount, 1n);
  t.is(child.coin.amount - outputs[0].coin.amount, finishFee);
});

interface StartedRecovery {
  custodyHash: Uint8Array;
  delegatedSpend: Spend;
  recoveryFinishMemberHash: Uint8Array;
  recoveryFinishMemberSpend: Spend;
  vault: Vault;
  delegatedPuzzleHash: Uint8Array;
  leftSideSubtreeHash: Uint8Array;
  recoveryTimelock: bigint;
}

// Spends a vault through its recovery path without submitting the transaction, so the
// caller can sign the start recovery message for the given vault version.
function startRecovery(
  sim: Simulator,
  clvm: Clvm,
  version: VaultVersion,
  recoveryMemberHash: (config: MemberConfig) => Uint8Array,
  addRecoveryMember: (
    mips: MipsSpend,
    config: MemberConfig,
    recovery: StartedRecovery,
  ) => void,
  importedAmount?: bigint,
): StartedRecovery {
  const custodyKey = K1Pair.fromSeed(1n);

  const config = new MemberConfig();
  const memberHash = k1MemberHash(config, custodyKey.pk, false);

  const recoveryTimelock = 1n;
  const timelock = timelockRestriction(recoveryTimelock);
  const recoveryConfig = config.withRestrictions([
    force1Of2Restriction(
      memberHash,
      0,
      treeHashPair(timelock.puzzleHash, clvm.nil().treeHash()),
      clvm.nil().treeHash(),
    ),
    ...preventVaultSideEffectsRestriction(),
    ...(version === VaultVersion.ForceSingletonRecreation
      ? [forceSingletonRecreationRestriction()]
      : []),
  ]);
  const recoveryHash = recoveryMemberHash(recoveryConfig);

  let vault = mintVault(
    sim,
    clvm,
    mOfNHash(config.withTopLevel(true), 1, [memberHash, recoveryHash]),
  );

  if (importedAmount !== undefined) {
    vault = vault.child(vault.info.custodyHash, importedAmount);
    sim.insertCoin(vault.coin);
  }

  const recoveryFinishMemberSpend = clvm.delegatedSpend([
    clvm.createCoin(vault.info.custodyHash, 1n, null),
    clvm.assertSecondsRelative(recoveryTimelock),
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
    clvm.createCoin(custodyHash, vault.coin.amount, null),
    clvm.assertMyAmount(vault.coin.amount),
  ]);

  const recovery = {
    custodyHash,
    delegatedSpend,
    recoveryFinishMemberHash,
    recoveryFinishMemberSpend,
    vault,
    delegatedPuzzleHash: delegatedSpend.puzzle.treeHash(),
    leftSideSubtreeHash: memberHash,
    recoveryTimelock,
  };

  const mips = clvm.mipsSpend(vault.coin, delegatedSpend);
  mips.mOfN(config.withTopLevel(true), 1, [memberHash, recoveryHash]);
  addRecoveryMember(mips, recoveryConfig, recovery);
  mips.preventVaultSideEffects();
  if (version === VaultVersion.ForceSingletonRecreation) {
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

  return recovery;
}

test("signs and verifies vault messages", (t) => {
  const sim = new Simulator();
  const clvm = new Clvm();

  const r1 = R1Pair.fromSeed(1n);
  const passkey = R1Pair.fromSeed(2n);

  const config = new MemberConfig();
  const r1Hash = r1MemberHash(config, r1.pk, true);
  const passkeyHash = passkeyMemberHash(config, passkey.pk, true);

  const vault = mintVault(
    sim,
    clvm,
    mOfNHash(config.withTopLevel(true), 2, [r1Hash, passkeyHash]),
  );

  const messages = [
    Buffer.from("Sign in to example.com\nNonce: 4f9a2c", "utf-8"),
    Buffer.from([0xff, 0x00, 0x80]),
  ];
  const envelope = vaultMessageEnvelope(clvm, vault, messages);

  // Clear signing shows the messages, and that the vault is recreated as it was.
  const tx = parseVaultTransaction(
    clvm,
    new Reveals(clvm),
    vault.info.launcherId,
    envelope,
  );
  t.deepEqual(
    tx.signedMessages.map((message) => Buffer.from(message)),
    messages,
  );
  t.deepEqual(tx.vaultChild?.custodyHash, vault.info.custodyHash);
  t.is(tx.vaultChild?.amount, vault.coin.amount);
  t.is(tx.spends.length, 0);

  // Each member signs the envelope for the vault's puzzle hash, as with any fast forward signature.
  const message = sha256(
    calculateVaultPuzzleMessage(
      envelope.puzzle.treeHash(),
      vault.coin.puzzleHash,
    ),
  );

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
  const challengeIndex = clientDataJSON.indexOf('"challenge":');

  const mips = clvm.mipsSpend(vault.coin, envelope);
  mips.mOfN(config.withTopLevel(true), 2, [r1Hash, passkeyHash]);
  mips.r1Member(config, r1.pk, r1.sk.signPrehashed(message), true);
  mips.passkeyMember(
    config,
    passkey.pk,
    passkey.sk.signPrehashed(
      sha256(Buffer.concat([authenticatorData, sha256(clientDataJSON)])),
    ),
    authenticatorData,
    clientDataJSON,
    challengeIndex,
    true,
  );

  // The vault is spent like any other transaction, and the signed spend is the proof.
  mips.spendVault(vault);
  const [coinSpend] = clvm.coinSpends();
  const proof = new VaultMessageProof(coinSpend, Signature.infinity(), []);

  const encoded = proof.encodeString();
  t.true(encoded.startsWith("vaultsig1"));

  for (const decoded of [
    VaultMessageProof.decodeString(encoded),
    VaultMessageProof.decode(proof.encode()),
  ]) {
    t.deepEqual(
      verifyVaultSignedMessage(
        decoded,
        vault.info.launcherId,
        vault.info.custodyHash,
        GENESIS_CHALLENGE,
      ).map((message) => Buffer.from(message)),
      messages,
    );
  }

  t.throws(() =>
    verifyVaultSignedMessage(
      proof,
      vault.info.launcherId,
      mOfNHash(config.withTopLevel(true), 1, [r1Hash, passkeyHash]),
      GENESIS_CHALLENGE,
    ),
  );
  t.throws(() =>
    verifyVaultSignedMessage(
      proof,
      new Uint8Array(32),
      vault.info.custodyHash,
      GENESIS_CHALLENGE,
    ),
  );

  // A lower maximum cost bounds the work done to verify a proof.
  t.throws(() =>
    verifyVaultSignedMessage(
      proof,
      vault.info.launcherId,
      vault.info.custodyHash,
      GENESIS_CHALLENGE,
      1_000_000n,
    ),
  );

  // The proof is a valid vault spend, but it can never be included on chain.
  t.throws(() => sim.spendCoins([coinSpend], []));
});

test("reads the vault a proof is for and checks it against the vault's coin", (t) => {
  const sim = new Simulator();
  const clvm = new Clvm();

  const alice = sim.bls(0n);
  const config = new MemberConfig().withTopLevel(true);
  const vault = mintVault(sim, clvm, blsMemberHash(config, alice.pk, false));

  const messages = [Buffer.from("Sign in to example.com", "utf-8")];
  const envelope = vaultMessageEnvelope(clvm, vault, messages);

  const mips = clvm.mipsSpend(vault.coin, envelope);
  mips.blsMember(config, alice.pk, false);
  mips.spendVault(vault);
  const [coinSpend] = clvm.coinSpends();

  const signature = alice.sk.sign(
    calculateVaultCoinMessage(
      envelope.puzzle.treeHash(),
      vault.coin.coinId(),
      GENESIS_CHALLENGE,
    ),
  );
  const proof = VaultMessageProof.decodeString(
    new VaultMessageProof(coinSpend, signature, []).encodeString(),
  );

  // The proof claims to be for this vault, which is only trusted once its puzzle hash matches the vault's coin.
  const info = proof.vaultInfo();
  t.deepEqual(info.launcherId, vault.info.launcherId);
  t.deepEqual(info.custodyHash, vault.info.custodyHash);
  t.deepEqual(info.puzzleHash(), vault.coin.puzzleHash);
  t.deepEqual(
    new VaultInfo(vault.info.launcherId, vault.info.custodyHash).puzzleHash(),
    vault.coin.puzzleHash,
  );

  t.deepEqual(
    verifyVaultSignedMessage(
      proof,
      vault.info.launcherId,
      info.custodyHash,
      GENESIS_CHALLENGE,
    ).map((message) => Buffer.from(message)),
    messages,
  );

  // A different custody hash gives a different puzzle hash for the same vault.
  t.notDeepEqual(
    new VaultInfo(
      vault.info.launcherId,
      blsMemberHash(config, sim.bls(0n).pk, false),
    ).puzzleHash(),
    vault.coin.puzzleHash,
  );

  // A proof whose puzzle isn't a vault singleton, such as a standard coin spend, has no vault info.
  const p2 = sim.bls(1n);
  clvm.spendCoin(p2.coin, clvm.standardSpend(p2.pk, clvm.delegatedSpend([])));
  const [standardSpend] = clvm.coinSpends();
  t.throws(() =>
    new VaultMessageProof(standardSpend, Signature.infinity(), []).vaultInfo(),
  );

  // Nor does a proof whose puzzle reveal doesn't match its coin.
  const mismatched = new VaultMessageProof(
    new CoinSpend(
      new Coin(
        vault.coin.parentCoinInfo,
        p2.coin.puzzleHash,
        vault.coin.amount,
      ),
      coinSpend.puzzleReveal,
      coinSpend.solution,
    ),
    signature,
    [],
  );
  t.throws(() => mismatched.vaultInfo());
});

// A fast-forwardable singleton member receives the controller's message by puzzle hash rather than coin id.
for (const [name, fastForward] of [
  ["coin id", false],
  ["fast forward", true],
] as const) {
  test(`signs and verifies vault messages with a vault controlled by another vault (${name})`, (t) => {
    const sim = new Simulator();
    const clvm = new Clvm();

    const alice = sim.bls(0n);
    const config = new MemberConfig().withTopLevel(true);

    const controller = mintVault(
      sim,
      clvm,
      blsMemberHash(config, alice.pk, false),
    );
    const vault = mintVault(
      sim,
      clvm,
      singletonMemberHash(config, controller.info.launcherId, fastForward),
    );

    const messages = [Buffer.from("Sign in to example.com", "utf-8")];
    const envelope = vaultMessageEnvelope(clvm, vault, messages);

    // The controller authorizes the controlled vault's envelope, and does nothing else.
    const controllerEnvelope = vaultControllerEnvelope(
      clvm,
      controller,
      vault.coin,
      envelope.puzzle.treeHash(),
      fastForward,
    );

    const mips = clvm.mipsSpend(vault.coin, envelope);
    mips.singletonMember(
      config,
      controller.info.launcherId,
      fastForward,
      controller.info.custodyHash,
      controller.coin.amount,
    );
    mips.spendVault(vault);

    const controllerMips = clvm.mipsSpend(controller.coin, controllerEnvelope);
    controllerMips.blsMember(config, alice.pk, false);
    controllerMips.spendVault(controller);

    const [vaultSpend, controllerSpend] = clvm.coinSpends();

    // Clear signing shows the controller authorizing the controlled vault to sign the messages.
    // The controlled vault's coin spend must be revealed, so that its puzzle can be checked to be a vault.
    const reveals = new Reveals(clvm);
    reveals.revealCoinSpend(vaultSpend);
    reveals.revealControlledVault(
      vault.coin,
      vault.info.launcherId,
      vault.info.custodyHash,
      envelope,
      null,
    );
    reveals.revealSigningVault(controller.info.custodyHash, controller.coin);
    const tx = parseVaultTransaction(
      clvm,
      reveals,
      controller.info.launcherId,
      controllerEnvelope,
    );
    t.true(tx.signsMessages());
    t.deepEqual(
      tx.signedMessages.map((message) => Buffer.from(message)),
      messages,
    );
    t.deepEqual(tx.launcherId, vault.info.launcherId);
    t.deepEqual(tx.custodyHash, vault.info.custodyHash);
    t.deepEqual(tx.signingVault?.puzzleHash, controller.coin.puzzleHash);
    t.deepEqual(tx.signingVault?.coin?.coinId(), controller.coin.coinId());
    t.is(tx.authorizationPath.length, 1);
    t.deepEqual(tx.authorizationPath[0].launcherId, vault.info.launcherId);
    t.deepEqual(
      tx.authorizationPath[0].controllerChild.custodyHash,
      controller.info.custodyHash,
    );

    const signature = alice.sk.sign(
      calculateVaultCoinMessage(
        controllerEnvelope.puzzle.treeHash(),
        controller.coin.coinId(),
        GENESIS_CHALLENGE,
      ),
    );
    const proof = new VaultMessageProof(vaultSpend, signature, [
      controllerSpend,
    ]);

    const decoded = VaultMessageProof.decodeString(proof.encodeString());
    t.deepEqual(
      verifyControlledVaultSignedMessage(
        decoded,
        vault.info.launcherId,
        vault.info.custodyHash,
        [controller.info],
        GENESIS_CHALLENGE,
      ).map((message) => Buffer.from(message)),
      messages,
    );

    // The controller's custody hash must be given.
    t.throws(() =>
      verifyVaultSignedMessage(
        proof,
        vault.info.launcherId,
        vault.info.custodyHash,
        GENESIS_CHALLENGE,
      ),
    );
  });
}

function mintVault(sim: Simulator, clvm: Clvm, custodyHash: Uint8Array): Vault {
  const p2 = sim.bls(1n);

  const { vault, parentConditions } = clvm.mintVault(
    p2.coin.coinId(),
    custodyHash,
    clvm.nil(),
  );

  clvm.spendCoin(
    p2.coin,
    clvm.standardSpend(p2.pk, clvm.delegatedSpend(parentConditions)),
  );

  sim.spendCoins(clvm.coinSpends(), [p2.sk]);

  return vault;
}

for (const [name, version, revealFixedPath, isMessageBound] of [
  [
    "a fixed puzzle member fixed path",
    P2ConditionsOrSingletonVersion.FixedPuzzleMember,
    true,
    true,
  ],
  ["a legacy fixed path", P2ConditionsOrSingletonVersion.Legacy, true, false],
  [
    "an unrevealed fixed path",
    P2ConditionsOrSingletonVersion.FixedPuzzleMember,
    false,
    false,
  ],
] as const) {
  test(`only trusts a p2 conditions or singleton spend with ${name}`, (t) => {
    const clvm = new Clvm();

    const launcherId = new Uint8Array(32).fill(1);
    const custodyHash = new Uint8Array(32).fill(2);
    const bob = new Uint8Array(32).fill(3);

    // The fixed path outputs these conditions, such as an offer's settlement payment. It's revealed with the tree
    // hash of the conditions, and committed to with the tree hash of them quoted.
    const fixedConditions = [clvm.createCoin(bob, 1000n, null)];
    const conditionsHash = clvm.alloc(fixedConditions).treeHash();
    const quotedConditionsHash = clvm
      .delegatedSpend(fixedConditions)
      .puzzle.treeHash();

    const p2 = P2ConditionsOrSingleton.fromQuotedConditionsHash(
      launcherId,
      0n,
      quotedConditionsHash,
      version,
    );

    const coin = new Coin(new Uint8Array(32).fill(4), p2.puzzleHash(), 1000n);

    // The vault spends the coin with its singleton path instead, which reserves a fee.
    const coinDelegatedSpend = clvm.delegatedSpend([
      clvm.assertMyCoinId(coin.coinId()),
      clvm.createCoin(bob, 900n, null),
      clvm.reserveFee(100n),
    ]);

    const p2SingletonHash = singletonMemberHash(
      new MemberConfig(),
      launcherId,
      false,
    );
    const mips = clvm.mipsSpend(coin, coinDelegatedSpend);
    mips.singletonMember(
      new MemberConfig(),
      launcherId,
      false,
      custodyHash,
      1n,
    );
    mips.mOfN(new MemberConfig().withTopLevel(true), 1, [
      p2.fixedConditionsHash,
      p2SingletonHash,
    ]);
    clvm.spendCoin(coin, mips.spend(coin.puzzleHash));

    const delegatedSpend = clvm.delegatedSpend([
      clvm.createCoin(custodyHash, 1n, null),
      clvm.sendMessage(23, coinDelegatedSpend.puzzle.treeHash(), [
        clvm.alloc(coin.coinId()),
      ]),
    ]);

    const coinSpends = clvm.coinSpends();

    const reveals = () => {
      const reveals = Reveals.fromCoinSpends(clvm, coinSpends);

      if (revealFixedPath) {
        reveals.revealP2ConditionsOrSingletonFixedPath(p2, conditionsHash);
      } else {
        reveals.revealP2ConditionsOrSingleton(p2);
      }

      return reveals;
    };

    const tx = parseVaultTransaction(
      clvm,
      reveals(),
      launcherId,
      delegatedSpend,
    );

    t.is(tx.spends.length, 1);
    const [spend] = tx.spends;
    const custody = spend.custody.asP2ConditionsOrSingleton();
    t.is(custody?.fixedPathVersion, revealFixedPath ? version : null);
    t.is(custody?.isMessageBound(), isMessageBound);
    t.is(spend.custody.isMessageBound(), isMessageBound);

    // The fee and the child are only guaranteed if the fixed path can't receive the vault's message instead.
    t.is(tx.reservedFee, isMessageBound ? 100n : 0n);
    t.is(spend.children.length, 1);
    t.is(tx.assetFlows[0].outputAmount, isMessageBound ? 900n : 0n);
    t.is(tx.assetFlows[0].unaccountedAmount, isMessageBound ? 0n : 1000n);

    const strict = () =>
      parseVaultTransactionWithOptions(
        clvm,
        reveals(),
        launcherId,
        delegatedSpend,
        new ClearSigningOptions(false),
      );

    if (isMessageBound) {
      t.is(strict().reservedFee, 100n);
    } else {
      t.throws(strict, { message: /not bound to the vault's message/ });
    }
  });
}

test("rejects a p2 conditions or singleton fixed path that doesn't match", (t) => {
  const clvm = new Clvm();

  const p2 = P2ConditionsOrSingleton.fromQuotedConditionsHash(
    new Uint8Array(32).fill(1),
    0n,
    new Uint8Array(32).fill(2),
    P2ConditionsOrSingletonVersion.FixedPuzzleMember,
  );

  const reveals = new Reveals(clvm);

  t.throws(
    () =>
      reveals.revealP2ConditionsOrSingletonFixedPath(
        p2,
        new Uint8Array(32).fill(3),
      ),
    { message: /does not match the p2 conditions or singleton fixed path/ },
  );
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

  clvm.spendCoin(
    p2.coin,
    clvm.standardSpend(
      p2.pk,
      clvm.delegatedSpend([
        ...parentConditions,
        clvm.createCoin(
          p2PuzzleHash,
          amount,
          clvm.alloc([vault.info.launcherId]),
        ),
      ]),
    ),
  );

  sim.spendCoins(clvm.coinSpends(), [p2.sk]);

  return [vault, new Coin(p2.coin.coinId(), p2PuzzleHash, amount)];
}
