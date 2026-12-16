import test from "ava";

import {
  Action,
  blsMemberHash,
  calculateVaultCoinMessage,
  Cat,
  Clvm,
  CoinSpend,
  Constants,
  Delta,
  Did,
  Id,
  MemberConfig,
  Nft,
  NftMetadata,
  NotarizedPayment,
  OptionType,
  Outputs,
  parseVaultTransaction,
  Payment,
  PublicKey,
  Reveals,
  SecretKey,
  Simulator,
  singletonMemberHash,
  Spend,
  SpendBundle,
  Spends,
  TransferNftById,
  Vault,
  VaultTransaction,
} from "../index.js";

// The simulator validates signatures against testnet11's AGG_SIG_ME additional data.
const GENESIS_CHALLENGE = Buffer.from(
  "37a90eb5185a9c4439a91ddc98bbadce7b4feba060d50116a067de66bf236615",
  "hex",
);

const CONFIG = new MemberConfig().withTopLevel(true);

interface VaultSpend {
  outputs: Outputs;
  coinSpends: CoinSpend[];
  delegatedSpend: Spend;
}

/**
 * A vault with a BLS key whose transactions are built with the action system, in the same way as the Rust tests'
 * `TestVault`. Each coin the actions spend receives a message from the vault, and the vault itself is spent with a BLS
 * member that signs the coin message.
 */
class TestVault {
  key: { sk: SecretKey; pk: PublicKey };
  vault: Vault;
  p2PuzzleHash: Buffer;

  constructor(sim: Simulator, clvm: Clvm, balance: bigint) {
    const funding = sim.bls(balance + 1n);
    this.key = sim.bls(0n);

    const { vault, parentConditions } = clvm.mintVault(
      funding.coin.coinId(),
      blsMemberHash(CONFIG, this.key.pk, false),
      clvm.nil(),
    );

    this.vault = vault;
    this.p2PuzzleHash = singletonMemberHash(
      CONFIG,
      vault.info.launcherId,
      false,
    );

    clvm.spendCoin(
      funding.coin,
      clvm.standardSpend(
        funding.pk,
        clvm.delegatedSpend([
          ...parentConditions,
          clvm.createCoin(this.p2PuzzleHash, balance, null),
        ]),
      ),
    );

    sim.spendCoins(clvm.coinSpends(), [funding.sk]);
  }

  spends(clvm: Clvm): Spends {
    return new Spends(clvm, this.p2PuzzleHash);
  }

  addXch(sim: Simulator, spends: Spends) {
    for (const coin of sim.unspentCoins(this.p2PuzzleHash, false)) {
      spends.addXch(coin);
    }
  }

  /** Builds the transaction, without submitting it. */
  build(
    clvm: Clvm,
    spends: Spends,
    actions: Action[],
    omitMessageTo?: Buffer,
  ): VaultSpend {
    const finished = spends.prepare(spends.apply(actions));

    const conditions = [
      clvm.createCoin(
        this.vault.info.custodyHash,
        this.vault.coin.amount,
        null,
      ),
      ...finished.unplacedConditions(),
    ];

    for (const pending of finished.pendingSpends()) {
      const coin = pending.coin();
      const delegatedSpend = clvm.delegatedSpend(pending.conditions());

      // Puzzle sender, coin receiver.
      if (!omitMessageTo?.equals(coin.coinId())) {
        conditions.push(
          clvm.sendMessage(23, delegatedSpend.puzzle.treeHash(), [
            clvm.alloc(coin.coinId()),
          ]),
        );
      }

      const mips = clvm.mipsSpend(coin, delegatedSpend);
      mips.singletonMember(
        CONFIG,
        this.vault.info.launcherId,
        false,
        this.vault.info.custodyHash,
        this.vault.coin.amount,
      );
      finished.insert(coin.coinId(), mips.spend(pending.p2PuzzleHash()));
    }

    const outputs = finished.spend();

    const delegatedSpend = clvm.delegatedSpend(conditions);
    const mips = clvm.mipsSpend(this.vault.coin, delegatedSpend);
    mips.blsMember(CONFIG, this.key.pk, false);
    mips.spendVault(this.vault);

    return { outputs, coinSpends: clvm.coinSpends(), delegatedSpend };
  }

  parse(clvm: Clvm, spend: VaultSpend): VaultTransaction {
    return parseVaultTransaction(
      clvm,
      Reveals.fromCoinSpends(clvm, spend.coinSpends),
      this.vault.info.launcherId,
      spend.delegatedSpend,
    );
  }

  /** Signs the transaction with the coin message, submits it, and moves on to the vault's next coin. */
  submit(sim: Simulator, spend: VaultSpend) {
    const message = calculateVaultCoinMessage(
      spend.delegatedSpend.puzzle.treeHash(),
      this.vault.coin.coinId(),
      GENESIS_CHALLENGE,
    );

    sim.newTransaction(
      new SpendBundle(spend.coinSpends, this.key.sk.sign(message)),
    );

    this.vault = this.vault.child(this.vault.info.custodyHash, 1n);
  }

  /** Builds, parses and submits a transaction that spends the vault's XCH (and anything else already added). */
  spend(
    sim: Simulator,
    clvm: Clvm,
    actions: Action[],
    spends: Spends = this.spends(clvm),
  ): { outputs: Outputs; tx: VaultTransaction } {
    this.addXch(sim, spends);
    const spend = this.build(clvm, spends, actions);
    const tx = this.parse(clvm, spend);
    this.submit(sim, spend);
    return { outputs: spend.outputs, tx };
  }

  /** Builds and submits a transaction that clear signing rejects, and returns the error. */
  spendUnsupported(
    sim: Simulator,
    clvm: Clvm,
    actions: Action[],
    spends: Spends = this.spends(clvm),
  ): { outputs: Outputs; error: Error } {
    this.addXch(sim, spends);
    const spend = this.build(clvm, spends, actions);

    let error: Error | undefined;
    try {
      this.parse(clvm, spend);
    } catch (e) {
      error = e as Error;
    }

    this.submit(sim, spend);

    if (!error) throw new Error("expected clear signing to fail");
    return { outputs: spend.outputs, error };
  }
}

function flow(tx: VaultTransaction, predicate: (flow: any) => boolean) {
  const found = tx.assetFlows.filter((flow) => predicate(flow.asset));
  if (found.length !== 1) throw new Error("expected exactly one asset flow");
  const [flow] = found;
  return {
    input: flow.inputAmount,
    output: flow.outputAmount,
    issued: flow.issuedAmount,
    melted: flow.meltedAmount,
    received: flow.receivedAmount,
    paid: flow.paidAmount,
    unaccounted: flow.unaccountedAmount,
  };
}

const xchFlow = (tx: VaultTransaction) => flow(tx, (asset) => asset.isXch());

const catFlow = (tx: VaultTransaction, assetId: Uint8Array) =>
  flow(tx, (asset) => asset.asCat()?.assetId.equals(assetId) ?? false);

const nftFlow = (tx: VaultTransaction, launcherId: Uint8Array) =>
  flow(tx, (asset) => asset.asNft()?.launcherId.equals(launcherId) ?? false);

function zero() {
  return {
    input: 0n,
    output: 0n,
    issued: 0n,
    melted: 0n,
    received: 0n,
    paid: 0n,
    unaccounted: 0n,
  };
}

function childCats(tx: VaultTransaction): Cat[] {
  return tx.spends.flatMap((spend) =>
    spend.children.flatMap((child) => child.asset.asCat() ?? []),
  );
}

function childNfts(tx: VaultTransaction): Nft[] {
  return tx.spends.flatMap((spend) =>
    spend.children.flatMap((child) => child.asset.asNft() ?? []),
  );
}

// A TAIL that allows anything, which clear signing doesn't recognise.
function anyoneTail(clvm: Clvm): Spend {
  return new Spend(clvm.pair(clvm.int(1n), clvm.nil()), clvm.nil());
}

test("clear signs sending xch with a fee", (t) => {
  const sim = new Simulator();
  const clvm = new Clvm();

  const alice = new TestVault(sim, clvm, 1000n);
  const bob = sim.bls(0n);

  const { tx } = alice.spend(sim, clvm, [
    Action.send(Id.xch(), bob.puzzleHash, 900n, null),
    Action.fee(100n),
  ]);

  t.is(tx.reservedFee, 100n);
  t.is(tx.spends.length, 1);
  const [child] = tx.spends[0].children;
  t.deepEqual(child.memos.p2PuzzleHash, bob.puzzleHash);
  t.is(child.asset.coin().amount, 900n);
  t.deepEqual(xchFlow(tx), { ...zero(), input: 1000n, output: 900n });
});

test("clear signs issuing, burning and melting a cat", (t) => {
  const sim = new Simulator();
  const clvm = new Clvm();

  // The extra mojo is left as XCH change, which receives the melted value later.
  const alice = new TestVault(sim, clvm, 1001n);
  const tailSpend = anyoneTail(clvm);

  const issued = alice.spend(sim, clvm, [
    Action.issueCat(tailSpend, null, 1000n),
  ]);
  const [cat] = issued.outputs.cat(Id.new(0n));
  const id = Id.existing(cat.info.assetId);

  // The TAIL isn't one that clear signing recognises, so the issuance isn't verified, but the eve CAT is still
  // created from XCH.
  t.is(issued.tx.issuances.length, 1);
  t.true(issued.tx.issuances[0].kind.isUnknown());
  t.false(issued.tx.issuances[0].verified);
  t.deepEqual(issued.tx.issuances[0].assetId, cat.info.assetId);
  t.deepEqual(
    childCats(issued.tx).map((cat) => cat.coin.amount),
    [1000n],
  );
  t.deepEqual(xchFlow(issued.tx), {
    ...zero(),
    input: 1001n,
    output: 1n,
    melted: 1000n,
  });
  t.deepEqual(catFlow(issued.tx, cat.info.assetId), {
    ...zero(),
    output: 1000n,
    issued: 1000n,
  });

  const burnSpends = alice.spends(clvm);
  burnSpends.addCat(cat);
  const burned = alice.spend(
    sim,
    clvm,
    [Action.burn(id, 100n, null)],
    burnSpends,
  );
  const burnedChild = burned.tx.spends
    .flatMap((spend) => spend.children)
    .find((child) => child.transferType.isBurned());
  t.truthy(burnedChild?.asset.asCat());
  t.is(burnedChild?.asset.coin().amount, 100n);

  const change = burned.outputs
    .cat(id)
    .find((cat) => cat.info.p2PuzzleHash.equals(alice.p2PuzzleHash));
  if (!change) throw new Error("missing change");
  t.is(change.coin.amount, 900n);

  // Melting with an unknown TAIL isn't verified either, so the melted value isn't counted.
  const meltSpends = alice.spends(clvm);
  meltSpends.addCat(change);
  const melted = alice.spend(
    sim,
    clvm,
    [Action.runTail(id, tailSpend, new Delta(0n, 900n))],
    meltSpends,
  );
  t.is(melted.tx.issuances.length, 1);
  t.is(melted.tx.issuances[0].extraDelta, -900n);
  t.false(melted.tx.issuances[0].verified);
  t.is(catFlow(melted.tx, cat.info.assetId).melted, 0n);
});

test("clear signs single issuance cats", (t) => {
  const sim = new Simulator();
  const clvm = new Clvm();

  const alice = new TestVault(sim, clvm, 1000n);

  const { outputs, tx } = alice.spend(sim, clvm, [
    Action.singleIssueCat(null, 1000n),
  ]);
  const [cat] = outputs.cat(Id.new(0n));

  t.is(tx.issuances.length, 1);
  t.true(tx.issuances[0].kind.isUnknown());
  t.false(tx.issuances[0].verified);
  t.deepEqual(
    childCats(tx).map((child) => child.coin.coinId()),
    [cat.coin.coinId()],
  );
  t.deepEqual(xchFlow(tx), { ...zero(), input: 1000n, melted: 1000n });
  t.deepEqual(catFlow(tx, cat.info.assetId), {
    ...zero(),
    output: 1000n,
    issued: 1000n,
  });
});

test("clear signs revoking a cat", (t) => {
  const sim = new Simulator();
  const clvm = new Clvm();

  const alice = new TestVault(sim, clvm, 1000n);
  const bob = sim.bls(0n);

  // Alice issues a CAT that she can revoke, and sends it to Bob.
  const issued = alice.spend(sim, clvm, [
    Action.singleIssueCat(alice.p2PuzzleHash, 1000n),
    Action.send(
      Id.new(0n),
      bob.puzzleHash,
      1000n,
      clvm.alloc([bob.puzzleHash]),
    ),
  ]);
  const [bobsCat] = issued.outputs.cat(Id.new(0n));
  t.deepEqual(bobsCat.info.p2PuzzleHash, bob.puzzleHash);

  const spends = alice.spends(clvm);
  spends.addCatForRevocation(bobsCat);
  const { tx } = alice.spend(
    sim,
    clvm,
    [
      Action.send(
        Id.existing(bobsCat.info.assetId),
        alice.p2PuzzleHash,
        1000n,
        null,
      ),
    ],
    spends,
  );

  const spend = tx.spends.find((spend) => spend.asset.asCat());
  t.true(spend?.revoked);
  t.deepEqual(spend?.asset.coin().coinId(), bobsCat.coin.coinId());
  const [child] = spend?.children ?? [];
  t.deepEqual(child.memos.p2PuzzleHash, alice.p2PuzzleHash);
  t.deepEqual(child.asset.asCat()?.info.hiddenPuzzleHash, alice.p2PuzzleHash);
});

test("clear signs minting nfts, from xch and from an nft, and updating their metadata", (t) => {
  const sim = new Simulator();
  const clvm = new Clvm();

  const alice = new TestVault(sim, clvm, 2n);
  const royaltyPuzzleHash = Buffer.alloc(32, 1);

  const metadata = new NftMetadata(
    1n,
    1n,
    ["https://example.com/1"],
    null,
    [],
    null,
    [],
    null,
  );

  const minted = alice.spend(sim, clvm, [
    Action.mintNft(
      clvm,
      clvm.nftMetadata(metadata),
      Constants.nftMetadataUpdaterDefaultHash(),
      royaltyPuzzleHash,
      300,
      1n,
      null,
    ),
  ]);
  const parent = minted.outputs.nft(Id.new(0n));
  const [parentChild] = childNfts(minted.tx);
  t.deepEqual(parentChild.info.launcherId, parent.info.launcherId);
  t.deepEqual(parentChild.info.royaltyPuzzleHash, royaltyPuzzleHash);
  t.is(parentChild.info.royaltyBasisPoints, 300);
  // The vault's 2 mojo coin is spent, and 1 mojo is melted into the NFT.
  t.deepEqual(xchFlow(minted.tx), {
    ...zero(),
    input: 2n,
    output: 1n,
    melted: 1n,
  });

  // Mint a second NFT from the first, and update the first's metadata.
  const metadataUpdate = new Spend(
    clvm.nftMetadataUpdaterDefault(),
    clvm.list([clvm.string("u"), clvm.string("https://example.com/2")]),
  );

  const spends = alice.spends(clvm);
  spends.addNft(parent);
  const { outputs, tx } = alice.spend(
    sim,
    clvm,
    [
      Action.mintNft(
        clvm,
        clvm.nil(),
        Constants.nftMetadataUpdaterDefaultHash(),
        royaltyPuzzleHash,
        0,
        1n,
        Id.existing(parent.info.launcherId),
      ),
      Action.updateNft(Id.existing(parent.info.launcherId), [metadataUpdate]),
    ],
    spends,
  );

  const updated = outputs.nft(Id.existing(parent.info.launcherId));
  const child = outputs.nft(Id.new(0n));

  const nfts = childNfts(tx);
  const updatedChild = nfts.find((nft) =>
    nft.info.launcherId.equals(parent.info.launcherId),
  );
  t.true(
    updatedChild?.info.metadata.unparse().includes("https://example.com/2"),
  );
  t.deepEqual(
    updatedChild?.info.metadata.treeHash(),
    updated.info.metadata.treeHash(),
  );

  const mintedChild = nfts.find((nft) =>
    nft.info.launcherId.equals(child.info.launcherId),
  );
  t.deepEqual(mintedChild?.info.p2PuzzleHash, alice.p2PuzzleHash);

  // The launcher is created by the parent NFT with an amount of 0, so the minted NFT's mojo comes from an XCH coin
  // that's spent without creating anything. That's currently shown as unaccounted for, rather than melted.
  t.deepEqual(xchFlow(tx), { ...zero(), input: 1n, unaccounted: 1n });
  t.deepEqual(nftFlow(tx, parent.info.launcherId), {
    ...zero(),
    input: 1n,
    output: 1n,
  });
  t.deepEqual(nftFlow(tx, child.info.launcherId), {
    ...zero(),
    input: 1n,
    output: 1n,
  });
});

test("clear signing verifies DID state and rejects a melt", (t) => {
  const sim = new Simulator();
  const clvm = new Clvm();

  const alice = new TestVault(sim, clvm, 3n);

  const created = alice.spend(sim, clvm, [Action.createEmptyDid()]);

  const did: Did = created.outputs.did(Id.new(0n));
  const id = Id.existing(did.info.launcherId);

  t.true(
    created.tx.assetFlows.some((f) =>
      f.asset.asDid()?.equals(did.info.launcherId),
    ),
  );
  const recovery = Buffer.alloc(32, 7);
  const updateSpends = alice.spends(clvm);
  updateSpends.addDid(did);
  const updated = alice.spend(
    sim,
    clvm,
    [Action.updateDid(id, clvm.string("updated"), recovery, 1n)],
    updateSpends,
  );
  const didSpends = updated.tx.spends.filter((s) => s.asset.asDid());
  t.is(didSpends.length, 2);
  const output = updated.outputs.did(id);
  const child = didSpends
    .flatMap((s) => s.children)
    .find((c) => c.asset.coin().coinId().equals(output.coin.coinId()));
  t.deepEqual(child?.memos.p2PuzzleHash, alice.p2PuzzleHash);
  t.deepEqual(
    child?.asset.asDid()?.info.metadata.treeHash(),
    clvm.string("updated").treeHash(),
  );
  t.deepEqual(child?.asset.asDid()?.info.recoveryListHash, recovery);
  t.is(child?.asset.asDid()?.info.numVerificationsRequired, 1n);

  const mintSpends = alice.spends(clvm);
  mintSpends.addDid(updated.outputs.did(id));
  const minted = alice.spend(
    sim,
    clvm,
    [
      Action.mintNft(
        clvm,
        clvm.nil(),
        Constants.nftMetadataUpdaterDefaultHash(),
        alice.p2PuzzleHash,
        0,
        1n,
        id,
      ),
    ],
    mintSpends,
  );
  t.true(minted.tx.spends.some((s) => !!s.asset.asDid()));

  const meltSpends = alice.spends(clvm);
  meltSpends.addDid(minted.outputs.did(id));
  const melted = alice.spendUnsupported(
    sim,
    clvm,
    [Action.meltSingleton(id, 1n)],
    meltSpends,
  );
  t.regex(melted.error.message, /unknown custody puzzle/);
  t.deepEqual(melted.outputs.dids(), []);
});

test("clear signing rejects option contracts", (t) => {
  const sim = new Simulator();
  const clvm = new Clvm();

  const alice = new TestVault(sim, clvm, 2n);

  const minted = alice.spendUnsupported(sim, clvm, [
    Action.mintOption(
      alice.p2PuzzleHash,
      100n,
      Id.xch(),
      1n,
      OptionType.xch(5n),
      1n,
    ),
  ]);
  t.regex(minted.error.message, /unknown custody puzzle/);
  t.deepEqual(minted.outputs.options(), [Id.new(0n)]);
});

test("clear signs settling payments and royalties", (t) => {
  const sim = new Simulator();
  const clvm = new Clvm();

  const alice = new TestVault(sim, clvm, 0n);
  const bob = sim.bls(0n);
  const launcherId = Buffer.alloc(32, 2);
  const royaltyPuzzleHash = Buffer.alloc(32, 3);

  // An offered coin that the vault pays out of, such as when taking an offer.
  const settlementCoin = sim.newCoin(Constants.settlementPaymentHash(), 130n);

  const payment = new NotarizedPayment(Buffer.alloc(32, 4), [
    new Payment(bob.puzzleHash, 100n, null),
  ]);

  const spends = alice.spends(clvm);
  spends.addXch(settlementCoin);
  const { tx } = alice.spend(
    sim,
    clvm,
    [
      Action.settle(Id.xch(), payment),
      Action.settleRoyalty(clvm, Id.xch(), launcherId, royaltyPuzzleHash, 30n),
    ],
    spends,
  );

  // Both payments are asserted by the vault, but neither is to the vault.
  t.is(tx.assertedPayments.length, 2);
  t.is(tx.receivedPayments.length, 0);
  t.deepEqual(
    tx.externalPayments.map((payment) => [
      Buffer.from(payment.nonce),
      Buffer.from(payment.payment.puzzleHash),
      payment.payment.amount,
    ]),
    [
      [Buffer.alloc(32, 4), Buffer.from(bob.puzzleHash), 100n],
      [launcherId, royaltyPuzzleHash, 30n],
    ],
  );

  // The NFT isn't revealed, so the royalty can't be recognised as one.
  t.is(tx.externalPayments[1].royaltyBasisPoints, null);
  t.is(xchFlow(tx).paid, 130n);
});

for (const kind of ["did", "xchandles", "ordinary"]) {
  test(`clear signing matches a verified ${kind} owner only`, (t) => {
    const sim = new Simulator();
    const clvm = new Clvm();
    const alice = new TestVault(sim, clvm, 2n);
    const mint = (hash: Buffer) =>
      Action.mintNft(clvm, clvm.nil(), hash, alice.p2PuzzleHash, 0, 1n, null);
    const { outputs } = alice.spend(sim, clvm, [
      mint(Constants.nftMetadataUpdaterDefaultHash()),
      kind === "did"
        ? Action.createEmptyDid()
        : mint(
            kind === "xchandles"
              ? Constants.anyMetadataUpdaterHash()
              : Constants.nftMetadataUpdaterDefaultHash(),
          ),
    ]);
    const nft = outputs.nft(Id.new(0n));
    const id = Id.existing(nft.info.launcherId);
    const owner =
      kind === "did" ? outputs.did(Id.new(1n)) : outputs.nft(Id.new(1n));
    const build = (omit?: Buffer) => {
      const spends = alice.spends(clvm);
      spends.addNft(nft);
      if (kind === "did") spends.addDid(outputs.did(Id.new(1n)));
      else spends.addNft(outputs.nft(Id.new(1n)));
      return alice.build(
        clvm,
        spends,
        [
          Action.updateNft(
            id,
            [],
            new TransferNftById(Id.existing(owner.info.launcherId), []),
          ),
        ],
        omit,
      );
    };

    // The same approval conditions are revealed, but the vault never authorized that spend.
    const unlinked = alice.parse(clvm, build(owner.coin.coinId()));
    t.deepEqual(
      unlinked.nftOwnerAssignments[0].newOwner,
      owner.info.launcherId,
    );
    t.is(unlinked.nftOwnerAssignments[0].approval, null);

    const spend = build();
    const tx = alice.parse(clvm, spend);
    alice.submit(sim, spend);
    t.is(tx.nftOwnerAssignments.length, 1);
    const [change] = tx.nftOwnerAssignments;
    t.deepEqual(change.coinId, nft.coin.coinId());
    t.deepEqual(change.launcherId, nft.info.launcherId);
    t.is(change.previousOwner, null);
    t.deepEqual(change.newOwner, owner.info.launcherId);
    const approval = change.approval!;
    t.deepEqual(
      approval.asDid()?.coin.coinId(),
      kind === "did" ? owner.coin.coinId() : undefined,
    );
    t.deepEqual(
      approval.asXchandles()?.coin.coinId(),
      kind === "xchandles" ? owner.coin.coinId() : undefined,
    );
    t.deepEqual(
      approval.asOtherNft(),
      kind === "ordinary" ? owner.info.launcherId : null,
    );

    const ownerId = Id.existing(owner.info.launcherId);
    const again = alice.spends(clvm);
    again.addNft(spend.outputs.nft(id));
    if (kind === "did") again.addDid(spend.outputs.did(ownerId));
    else again.addNft(spend.outputs.nft(ownerId));
    const renewed = alice.spend(
      sim,
      clvm,
      [Action.updateNft(id, [], new TransferNftById(ownerId, []))],
      again,
    );
    const [reapproval] = renewed.tx.nftOwnerAssignments;
    t.deepEqual(reapproval.previousOwner, owner.info.launcherId);
    t.deepEqual(reapproval.newOwner, owner.info.launcherId);
    t.truthy(reapproval.approval);

    const spends = alice.spends(clvm);
    spends.addNft(renewed.outputs.nft(id));
    const cleared = alice.spend(
      sim,
      clvm,
      [Action.updateNft(id, [], new TransferNftById(null, []))],
      spends,
    );
    const [removal] = cleared.tx.nftOwnerAssignments;
    t.deepEqual(removal.previousOwner, owner.info.launcherId);
    t.is(removal.newOwner, null);
    t.is(removal.approval, null);
  });
}
