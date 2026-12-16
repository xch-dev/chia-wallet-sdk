import test from "ava";
import {
  Action,
  AssetInfo,
  BlsPair,
  calculateTradePriceAmounts,
  calculateTradePrices,
  Cat,
  catPuzzleHash,
  Clvm,
  Coin,
  CoinSpend,
  ConsensusConstants,
  Constants,
  decodeOffer,
  decodePartialOffer,
  Delta,
  Deltas,
  encodeOffer,
  encodePartialOffer,
  Id,
  minimumFee,
  Nft,
  NftAssetInfo,
  NftMetadata,
  NotarizedPayment,
  Offer,
  OptionType,
  PartialOfferAsset,
  PartialOfferBundle,
  PartialOfferInfo,
  Outputs,
  payableTradePrices,
  Payment,
  PendingSpend,
  recommendedFee,
  Relation,
  RequestedPayments,
  selectCoins,
  Signature,
  Simulator,
  Spend,
  SpendBundle,
  spendBundleCost,
  Spends,
  standardPuzzleHash,
  TransferNftById,
} from "../index.js";

class Wallet {
  pair: BlsPair;
  puzzleHash: Uint8Array;

  constructor(index: bigint) {
    this.pair = BlsPair.fromSeed(index);
    this.puzzleHash = standardPuzzleHash(this.pair.pk);
  }

  addXch(sim: Simulator, amount: bigint) {
    sim.newCoin(this.puzzleHash, amount);
  }

  fetchXch(sim: Simulator) {
    return sim.unspentCoins(this.puzzleHash, false);
  }

  fetchCatCoins(sim: Simulator, assetId: Uint8Array) {
    return sim.unspentCoins(catPuzzleHash(assetId, this.puzzleHash), false);
  }

  fetchCat(sim: Simulator, coin: Coin) {
    const parentSpend = sim.coinSpend(coin.parentCoinInfo);
    if (!parentSpend) throw new Error("Parent spend not found");

    const clvm = new Clvm();
    const puzzle = clvm.deserialize(parentSpend.puzzleReveal).puzzle();
    const solution = clvm.deserialize(parentSpend.solution);
    const children = puzzle.parseChildCats(parentSpend.coin, solution) ?? [];
    const cat = children.find((cat) => cat.coin.coinId().equals(coin.coinId()));
    if (!cat) throw new Error("Cat not found");

    return cat;
  }

  balance(sim: Simulator, id: Id) {
    const existing = id.asExisting();

    if (id.isXch()) {
      return this.fetchXch(sim).reduce((acc, coin) => acc + coin.amount, 0n);
    } else if (existing) {
      return this.fetchCatCoins(sim, existing).reduce(
        (acc, coin) => acc + coin.amount,
        0n,
      );
    } else {
      return 0n;
    }
  }

  selectCoins(
    sim: Simulator,
    spends: Spends,
    actions: Action[],
    reservedNfts: Map<string, Nft>,
  ) {
    const deltas = Deltas.fromActions(actions);

    for (const id of deltas.ids()) {
      const delta = deltas.get(id) ?? new Delta(0n, 0n);

      let required = delta.output - delta.input;

      if (required < 0n) {
        required = 0n;
      }

      if (deltas.isNeeded(id) && required === 0n) {
        required = 1n;
      }

      if (required === 0n) {
        continue;
      }

      const existing = id.asExisting();

      if (id.isXch()) {
        const coins = this.fetchXch(sim);

        for (const selectedCoin of selectCoins(coins, required)) {
          spends.addXch(selectedCoin);
        }
      } else if (existing) {
        const assetHex = Buffer.from(existing).toString("hex");
        const reserved = reservedNfts.get(assetHex);
        if (reserved) {
          spends.addNft(reserved);
          reservedNfts.delete(assetHex);
          continue;
        }
        const coins = this.fetchCatCoins(sim, existing);

        for (const selectedCoin of selectCoins(coins, required)) {
          spends.addCat(this.fetchCat(sim, selectedCoin));
        }
      }
    }
  }

  spend(
    sim: Simulator,
    clvm: Clvm,
    actions: Action[],
    extras?: { nfts?: Nft[] },
  ): Outputs {
    // Create a Spends object and insert coins we want to spend
    const spends = new Spends(clvm, this.puzzleHash);
    const reservedNfts = new Map<string, Nft>();
    if (extras?.nfts) {
      for (const nft of extras.nfts) {
        const launcherId = nft.info.launcherId as Uint8Array;
        reservedNfts.set(Buffer.from(launcherId).toString("hex"), nft);
      }
    }
    this.selectCoins(sim, spends, actions, reservedNfts);

    // Apply actions and finish the proposed spends with the deltas
    const deltas = spends.apply(actions);
    const finished = spends.prepare(deltas);

    // Use the p2 puzzles to calculate the actual spends
    for (const spend of finished.pendingSpends()) {
      finished.insert(
        spend.coin().coinId(),
        clvm.standardSpend(
          this.pair.pk,
          clvm.delegatedSpend(spend.conditions()),
        ),
      );
    }

    // Finalize everything
    const outputs = finished.spend();
    sim.spendCoins(clvm.coinSpends(), [this.pair.sk]);

    return outputs;
  }

  // Builds the coin spends for the coins already added to the spends, without submitting them
  build(
    clvm: Clvm,
    spends: Spends,
    actions: Action[],
    relation?: Relation,
  ): { outputs: Outputs; coinSpends: CoinSpend[] } {
    const deltas = spends.apply(actions);
    const finished = spends.prepare(deltas, relation);

    for (const spend of finished.pendingSpends()) {
      finished.insert(
        spend.coin().coinId(),
        clvm.standardSpend(
          this.pair.pk,
          clvm.delegatedSpend(spend.conditions()),
        ),
      );
    }

    const outputs = finished.spend();
    return { outputs, coinSpends: clvm.coinSpends() };
  }

  // Finds the unspent CATs hinted to this wallet, by parsing their parent spends
  hintedCats(sim: Simulator): Cat[] {
    return sim
      .unspentCoins(this.puzzleHash, true)
      .filter((coin) => !coin.puzzleHash.equals(this.puzzleHash))
      .map((coin) => this.fetchCat(sim, coin));
  }

  // Spends the coins that have already been added to the spends, without any coin selection
  finish(
    sim: Simulator,
    clvm: Clvm,
    spends: Spends,
    actions: Action[],
    relation?: Relation,
  ): Outputs {
    const deltas = spends.apply(actions);
    const finished = spends.prepare(deltas, relation);

    for (const spend of finished.pendingSpends()) {
      finished.insert(
        spend.coin().coinId(),
        clvm.standardSpend(
          this.pair.pk,
          clvm.delegatedSpend(spend.conditions()),
        ),
      );
    }

    const outputs = finished.spend();
    sim.spendCoins(clvm.coinSpends(), [this.pair.sk]);

    return outputs;
  }
}

test("send xch", (t) => {
  const sim = new Simulator();
  const clvm = new Clvm();

  const alice = new Wallet(0n);
  const bob = new Wallet(1n);

  alice.addXch(sim, 1000n);

  // Send 250 mojos to Bob
  alice.spend(sim, clvm, [Action.send(Id.xch(), bob.puzzleHash, 250n)]);

  // Make sure that Bob can spend his new coin
  bob.spend(sim, clvm, [Action.send(Id.xch(), alice.puzzleHash, 250n)]);

  // And Alice got her change back automatically
  for (let i = 0; i < 10; i++) {
    alice.spend(sim, clvm, [Action.send(Id.xch(), alice.puzzleHash, 750n)]);
  }

  // Alice has a total of 1000 mojos since Bob sent the 250 mojos back
  alice.spend(sim, clvm, [Action.send(Id.xch(), alice.puzzleHash, 1000n)]);

  // However, Alice cannot spend money she doesn't have
  t.throws(() => {
    alice.spend(sim, clvm, [Action.send(Id.xch(), alice.puzzleHash, 1001n)]);
  });
});

test("issue and send a cat", (t) => {
  const sim = new Simulator();
  const clvm = new Clvm();

  const alice = new Wallet(0n);
  const bob = new Wallet(1n);

  alice.addXch(sim, 1000n);

  // Issue a CAT
  const outputs = alice.spend(sim, clvm, [Action.singleIssueCat(null, 1000n)]);
  const id = Id.existing(outputs.cat(outputs.cats()[0])[0].info.assetId);

  // Send 250 mojos to Bob
  alice.spend(sim, clvm, [Action.send(id, bob.puzzleHash, 250n)]);

  // Make sure that Bob can spend his new coin
  bob.spend(sim, clvm, [Action.send(id, alice.puzzleHash, 250n)]);

  // And Alice got her change back automatically
  for (let i = 0; i < 10; i++) {
    alice.spend(sim, clvm, [Action.send(id, alice.puzzleHash, 750n)]);
  }

  // Alice has a total of 1000 mojos since Bob sent the 250 mojos back
  alice.spend(sim, clvm, [Action.send(id, alice.puzzleHash, 1000n)]);

  // However, Alice cannot spend money she doesn't have
  t.throws(() => {
    alice.spend(sim, clvm, [Action.send(id, alice.puzzleHash, 1001n)]);
  });
});

test("mint and update nft metadata", (t) => {
  const sim = new Simulator();
  const clvm = new Clvm();

  const alice = new Wallet(2n);
  alice.addXch(sim, 2_000n);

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

  const mint = Action.mintNft(
    clvm,
    clvm.nftMetadata(metadata),
    Constants.nftMetadataUpdaterDefaultHash(),
    alice.puzzleHash,
    0,
    1n,
    null,
  );

  const metadataUpdate = new Spend(
    clvm.nftMetadataUpdaterDefault(),
    clvm.list([clvm.string("u"), clvm.string("https://example.com/2")]),
  );

  const update = Action.updateNft(Id.new(0n), [metadataUpdate]);

  const outputs = alice.spend(sim, clvm, [mint, update]);

  const nftId = outputs.nfts()[0];
  const nft = outputs.nft(nftId);
  const metadataSource = nft.info.metadata.unparse();

  t.is(outputs.nfts().length, 1);
  t.is(nftId.asNew(), 0n);
  t.truthy(sim.coinState(nft.coin.coinId()));
  t.truthy(metadataSource);
  t.true(metadataSource?.includes("https://example.com/2") ?? false);
});

test("update existing nft metadata", (t) => {
  const sim = new Simulator();
  const clvm = new Clvm();

  const alice = new Wallet(3n);
  alice.addXch(sim, 2_000n);

  // Mint the NFT that we will update later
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

  const mint = Action.mintNft(
    clvm,
    clvm.nftMetadata(metadata),
    Constants.nftMetadataUpdaterDefaultHash(),
    alice.puzzleHash,
    0,
    1n,
    null,
  );

  const mintOutputs = alice.spend(sim, clvm, [mint]);
  const mintedId = mintOutputs.nfts()[0];
  const mintedNft = mintOutputs.nft(mintedId);

  // Update the metadata using the existing NFT
  const metadataUpdate = new Spend(
    clvm.nftMetadataUpdaterDefault(),
    clvm.list([clvm.string("u"), clvm.string("https://example.com/2")]),
  );

  const update = Action.updateNft(Id.existing(mintedNft.info.launcherId), [
    metadataUpdate,
  ]);

  const outputs = alice.spend(sim, clvm, [update], { nfts: [mintedNft] });

  const updatedNft = outputs.nft(Id.existing(mintedNft.info.launcherId));
  const previousState = sim.coinState(mintedNft.coin.coinId());
  const metadataSource = updatedNft.info.metadata.unparse();

  t.truthy(previousState);
  t.not(previousState?.spentHeight, null);
  t.truthy(sim.coinState(updatedNft.coin.coinId()));
  t.deepEqual(outputs.nfts(), [Id.existing(mintedNft.info.launcherId)]);
  t.truthy(metadataSource);
  t.true(metadataSource?.includes("https://example.com/2") ?? false);
});

test("mint an nft from an nft and assign it", (t) => {
  const sim = new Simulator();
  const clvm = new Clvm();

  const alice = new Wallet(19n);
  alice.addXch(sim, 2n);

  const outputs = alice.spend(sim, clvm, [
    Action.mintNft(
      clvm,
      clvm.nil(),
      Constants.nftMetadataUpdaterDefaultHash(),
      alice.puzzleHash,
      0,
      1n,
      null,
    ),
    Action.mintNft(
      clvm,
      clvm.nil(),
      Constants.nftMetadataUpdaterDefaultHash(),
      alice.puzzleHash,
      0,
      1n,
      Id.new(0n),
    ),
    Action.updateNft(Id.new(1n), [], new TransferNftById(Id.new(0n), [])),
  ]);

  const parent = outputs.nft(Id.new(0n));
  const child = outputs.nft(Id.new(1n));

  t.is(parent.info.currentOwner, null);
  t.deepEqual(child.info.currentOwner, parent.info.launcherId);
  t.is(sim.coinState(parent.coin.coinId())?.spentHeight, null);
  t.is(sim.coinState(child.coin.coinId())?.spentHeight, null);
});

test("create, update, send, and melt a did", (t) => {
  const sim = new Simulator();
  const clvm = new Clvm();

  const alice = new Wallet(4n);
  const bob = new Wallet(5n);

  alice.addXch(sim, 1n);

  const created = alice.spend(sim, clvm, [Action.createEmptyDid()]);
  t.deepEqual(created.dids(), [Id.new(0n)]);

  const did = created.did(Id.new(0n));
  const id = Id.existing(did.info.launcherId);

  const spends = new Spends(clvm, alice.puzzleHash);
  spends.addDid(did);

  const sent = alice.finish(sim, clvm, spends, [
    Action.updateDid(id, clvm.string("updated"), null, 1n),
    Action.send(id, bob.puzzleHash, 1n, clvm.alloc([bob.puzzleHash])),
  ]);

  const updated = sent.did(id);
  t.deepEqual(updated.info.p2PuzzleHash, bob.puzzleHash);
  t.is(updated.info.numVerificationsRequired, 1n);
  t.is(updated.info.metadata.toString(), "updated");
  t.is(sim.coinState(updated.coin.coinId())?.spentHeight, null);

  // The melted value is returned as change, so an XCH coin must be selected as well
  t.true(Deltas.fromActions([Action.meltSingleton(id, 1n)]).isNeeded(Id.xch()));

  const bobCoin = sim.newCoin(bob.puzzleHash, 0n);
  const meltSpends = new Spends(clvm, bob.puzzleHash);
  meltSpends.addDid(updated);
  meltSpends.addXch(bobCoin);

  const melted = bob.finish(sim, clvm, meltSpends, [
    Action.meltSingleton(id, 1n),
  ]);

  t.deepEqual(melted.dids(), []);
  t.is(bob.balance(sim, Id.xch()), 1n);
});

test("create, parse, and send a metadata singleton", (t) => {
  const sim = new Simulator();
  const clvm = new Clvm();

  const alice = new Wallet(6n);
  const bob = new Wallet(7n);

  alice.addXch(sim, 1n);
  const [coin] = alice.fetchXch(sim);

  // A DataLayer store, whose metadata is its root and whose updater is `11`
  const root = Buffer.alloc(32, 1);
  const updaterHash = clvm.int(11n).treeHash();

  const created = clvm.createEveMetadataSingleton(
    coin.coinId(),
    clvm.alloc([root]),
    updaterHash,
    alice.puzzleHash,
  );
  clvm.spendStandardCoin(
    coin,
    alice.pair.pk,
    clvm.delegatedSpend(created.parentConditions),
  );

  const foreign = new Clvm().alloc([root]);
  t.throws(() => created.metadataSingleton.child(alice.puzzleHash, foreign), {
    message: /different CLVM/,
  });
  t.throws(
    () => clvm.createEveMetadataSingleton(coin.coinId(), foreign, updaterHash, alice.puzzleHash),
    { message: /different CLVM/ },
  );

  const child = clvm.spendMetadataSingleton(
    created.metadataSingleton,
    clvm.standardSpend(
      alice.pair.pk,
      clvm.delegatedSpend([
        clvm.createCoin(alice.puzzleHash, 1n, clvm.alloc([alice.puzzleHash])),
      ]),
    ),
  );
  if (!child) throw new Error("Metadata singleton not created");
  sim.spendCoins(clvm.coinSpends(), [alice.pair.sk]);

  const parentSpend = sim.coinSpend(child.coin.parentCoinInfo);
  if (!parentSpend) throw new Error("Parent spend not found");

  const puzzle = clvm.deserialize(parentSpend.puzzleReveal).puzzle();
  const solution = clvm.deserialize(parentSpend.solution);
  t.is(puzzle.parseNft(parentSpend.coin, solution), null);
  t.deepEqual(
    puzzle.parseMetadataSingletonInfo()?.info.launcherId,
    created.metadataSingleton.info.launcherId,
  );

  // Cached curry arguments are writable and can belong to another allocator.
  const altered = puzzle.clone();
  altered.args = new Clvm().nil();
  t.deepEqual(altered.parseMetadataSingletonInfo()?.info.launcherId, created.metadataSingleton.info.launcherId);
  t.deepEqual(altered.parseMetadataSingleton(parentSpend.coin, solution)?.metadataSingleton.coin.coinId(), parentSpend.coin.coinId());
  t.deepEqual(altered.parseChildMetadataSingleton(parentSpend.coin, solution)?.coin.coinId(), child.coin.coinId());

  const parent = puzzle.parseMetadataSingleton(parentSpend.coin, solution);
  t.deepEqual(
    parent?.metadataSingleton.coin.coinId(),
    created.metadataSingleton.coin.coinId(),
  );
  t.deepEqual(parent?.p2Puzzle.puzzleHash, alice.puzzleHash);

  const parsed = puzzle.parseChildMetadataSingleton(parentSpend.coin, solution);
  if (!parsed) throw new Error("Metadata singleton not parsed");
  t.deepEqual(parsed.coin.coinId(), child.coin.coinId());
  t.deepEqual(parsed.info.puzzleHash(), parsed.coin.puzzleHash);
  t.deepEqual(
    created.metadataSingleton.child(alice.puzzleHash, clvm.alloc([root])).coin.coinId(),
    child.coin.coinId(),
  );
  t.deepEqual(
    created.metadataSingleton.childWith(parsed.info).coin.coinId(),
    child.coin.coinId(),
  );
  const larger = parsed.clone();
  larger.coin = new Coin(parsed.coin.parentCoinInfo, parsed.coin.puzzleHash, 3n);
  const expected = new Coin(larger.coin.coinId(), parsed.info.puzzleHash(), 1n);
  t.deepEqual(larger.childWith(parsed.info, 1n).coin.coinId(), expected.coinId());
  t.deepEqual(
    larger.child(alice.puzzleHash, parsed.info.metadata, 1n).coin.coinId(),
    expected.coinId(),
  );
  t.deepEqual(parsed.info.metadata.treeHash(), clvm.alloc([root]).treeHash());
  t.deepEqual(parsed.info.metadataUpdaterPuzzleHash, updaterHash);

  const id = Id.existing(parsed.info.launcherId);
  const spends = new Spends(clvm, alice.puzzleHash);
  spends.addMetadataSingleton(parsed);
  t.deepEqual(spends.p2PuzzleHashes(), [alice.puzzleHash, parsed.info.p2PuzzleHash]);
  t.deepEqual(spends.nonSettlementCoinIds(), [parsed.coin.coinId()]);

  const proof = created.metadataSingleton.childProof();
  t.deepEqual(proof.parentParentCoinInfo, parsed.proof.parentParentCoinInfo);
  t.deepEqual(proof.parentInnerPuzzleHash, parsed.proof.parentInnerPuzzleHash);
  t.is(proof.parentAmount, parsed.proof.parentAmount);

  const finished = spends.prepare(spends.apply([
    Action.send(id, bob.puzzleHash, 1n, clvm.alloc([bob.puzzleHash])),
  ]));
  const [pending] = finished.pendingSpends();
  const singleton = pending.asMetadataSingleton();
  t.deepEqual(singleton?.coin.coinId(), parsed.coin.coinId());
  t.deepEqual(singleton?.info.metadata.treeHash(), parsed.info.metadata.treeHash());
  const local = clvm.standardSpend(alice.pair.pk, clvm.delegatedSpend(pending.conditions()));
  const coinId = pending.coin().coinId();
  t.throws(() => finished.insert(coinId, new Spend(foreign, local.solution)), {
    message: /different CLVM/,
  });
  t.throws(() => finished.insert(coinId, new Spend(local.puzzle, foreign)), {
    message: /different CLVM/,
  });
  finished.insert(coinId, local);
  const sent = finished.spend();
  sim.spendCoins(clvm.coinSpends(), [alice.pair.sk]);

  t.deepEqual(sent.metadataSingletons(), [id]);
  const received = sent.metadataSingleton(id);
  t.deepEqual(received.info.p2PuzzleHash, bob.puzzleHash);
  t.is(sim.coinState(received.coin.coinId())?.spentHeight, null);

  const melt = clvm.standardSpend(bob.pair.pk, clvm.delegatedSpend([clvm.meltSingleton()]));
  t.is(clvm.spendMetadataSingleton(received, melt), null);
  sim.spendCoins(clvm.coinSpends(), [bob.pair.sk]);
  const melted = sim.coinSpend(received.coin.coinId());
  if (!melted) throw new Error("Missing melt spend");
  const reveal = clvm.deserialize(melted.puzzleReveal).puzzle();
  t.is(reveal.parseChildMetadataSingleton(melted.coin, clvm.deserialize(melted.solution)), null);
});

test("singleton amount mismatch is rejected", (t) => {
  const clvm = new Clvm();
  const alice = new Wallet(6n);

  const spends = new Spends(clvm, alice.puzzleHash);
  spends.addXch(new Coin(new Uint8Array(32), alice.puzzleHash, 10n));

  t.throws(
    () =>
      spends.apply([
        Action.createEmptyDid(),
        Action.send(Id.new(0n), alice.puzzleHash, 3n),
      ]),
    { message: /amount does not match/ },
  );
});

test("insufficient funds are rejected", (t) => {
  const clvm = new Clvm();
  const alice = new Wallet(7n);

  const spends = new Spends(clvm, alice.puzzleHash);
  spends.addXch(new Coin(new Uint8Array(32), alice.puzzleHash, 10n));

  const deltas = spends.apply([
    Action.send(Id.xch(), alice.puzzleHash, 5n),
    Action.fee(6n),
  ]);

  t.throws(() => spends.prepare(deltas), { message: /insufficient/ });
});

test("mint and send an option", (t) => {
  const sim = new Simulator();
  const clvm = new Clvm();

  const alice = new Wallet(8n);
  const bob = new Wallet(9n);

  alice.addXch(sim, 10n);

  const minted = alice.spend(sim, clvm, [
    Action.mintOption(
      alice.puzzleHash,
      100n,
      Id.xch(),
      5n,
      OptionType.xch(3n),
      1n,
    ),
  ]);

  t.deepEqual(minted.options(), [Id.new(0n)]);

  const option = minted.option(Id.new(0n));
  const id = Id.existing(option.info.launcherId);
  const underlying = minted
    .xch()
    .find((coin) => coin.coinId().equals(option.info.underlyingCoinId));

  t.truthy(underlying);
  t.is(underlying?.amount, 5n);
  t.is(alice.balance(sim, Id.xch()), 4n);

  const spends = new Spends(clvm, alice.puzzleHash);
  spends.addOption(option);

  const sent = alice.finish(sim, clvm, spends, [
    Action.send(id, bob.puzzleHash, 1n, clvm.alloc([bob.puzzleHash])),
  ]);

  const bobOption = sent.option(id);
  t.deepEqual(bobOption.info.p2PuzzleHash, bob.puzzleHash);
  t.is(sim.coinState(bobOption.coin.coinId())?.spentHeight, null);
});

test("fee accessors and separate change puzzle hash", (t) => {
  const sim = new Simulator();
  const clvm = new Clvm();

  const alice = new Wallet(10n);
  const bob = new Wallet(11n);

  alice.addXch(sim, 10n);

  const spends = Spends.withSeparateChangePuzzleHash(
    clvm,
    alice.puzzleHash,
    bob.puzzleHash,
  );

  for (const coin of alice.fetchXch(sim)) {
    spends.addXch(coin);
  }

  const outputs = alice.finish(sim, clvm, spends, [
    Action.burn(Id.xch(), 2n),
    Action.fee(3n),
  ]);

  t.is(outputs.fee(), 3n);
  t.is(outputs.reservedFee(), 3n);
  t.is(alice.balance(sim, Id.xch()), 0n);
  t.is(bob.balance(sim, Id.xch()), 5n);
});

test("assert concurrent relation links every spend", (t) => {
  const sim = new Simulator();
  const clvm = new Clvm();

  const alice = new Wallet(12n);
  const bob = new Wallet(13n);

  for (let i = 0; i < 3; i++) {
    alice.addXch(sim, 5n);
  }

  const coins = alice.fetchXch(sim);

  const countConcurrent = (relation?: Relation) => {
    const spends = new Spends(clvm, alice.puzzleHash);

    for (const coin of coins) {
      spends.addXch(coin);
    }

    const deltas = spends.apply([Action.send(Id.xch(), bob.puzzleHash, 12n)]);
    const finished = spends.prepare(deltas, relation);

    return finished
      .pendingSpends()
      .map(
        (spend) =>
          spend
            .conditions()
            .filter((condition) => condition.parseAssertConcurrentSpend())
            .length,
      );
  };

  t.deepEqual(countConcurrent(), [0, 0, 0]);
  t.deepEqual(countConcurrent(Relation.Unrelated), [0, 0, 0]);
  t.deepEqual(countConcurrent(Relation.AssertConcurrent), [1, 1, 1]);

  const spends = new Spends(clvm, alice.puzzleHash);

  for (const coin of coins) {
    spends.addXch(coin);
  }

  alice.finish(
    sim,
    clvm,
    spends,
    [Action.send(Id.xch(), bob.puzzleHash, 12n)],
    Relation.AssertConcurrent,
  );

  t.is(bob.balance(sim, Id.xch()), 12n);
  t.is(alice.balance(sim, Id.xch()), 3n);
});

const settlementPuzzleHash = Constants.settlementPaymentHash();

test("offer cat for xch", (t) => {
  const sim = new Simulator();
  const clvm = new Clvm();

  const alice = new Wallet(14n);
  const bob = new Wallet(15n);

  alice.addXch(sim, 100n);
  bob.addXch(sim, 51n);

  const issued = alice.spend(sim, clvm, [Action.singleIssueCat(null, 100n)]);
  const cat = issued.cat(issued.cats()[0])[0];
  const assetId = cat.info.assetId;
  const id = Id.existing(assetId);

  // Alice offers 100 CAT for 50 XCH
  const requestedPayments = new RequestedPayments(clvm);
  requestedPayments.addXch(
    new NotarizedPayment(Offer.nonce([cat.coin.coinId()]), [
      new Payment(
        alice.puzzleHash,
        50n,
        clvm.list([clvm.atom(alice.puzzleHash)]),
      ),
    ]),
  );
  const assetInfo = new AssetInfo(clvm);

  const makerSpends = new Spends(clvm, alice.puzzleHash);
  makerSpends.addCat(cat);
  for (const assertion of requestedPayments.assertions(assetInfo)) {
    makerSpends.addRequiredCondition(assertion);
  }

  const maker = alice.build(
    clvm,
    makerSpends,
    [Action.send(id, settlementPuzzleHash, 100n)],
    Relation.AssertConcurrent,
  );

  const madeOffer = Offer.fromInputSpendBundle(
    clvm,
    new SpendBundle(maker.coinSpends, Signature.infinity()),
    requestedPayments,
    assetInfo,
  );

  // The offer survives being encoded and decoded
  const offer = Offer.fromSpendBundle(
    clvm,
    decodeOffer(encodeOffer(madeOffer.toSpendBundle())),
  );
  t.is(offer.offeredAmounts().cat(assetId), 100n);
  t.is(offer.offeredCats(assetId).length, 1);
  t.is(offer.requestedPayments().amounts().xch(), 50n);

  // Bob takes the offer and pays a fee
  const takerSpends = new Spends(clvm, bob.puzzleHash);
  takerSpends.addOfferedCoins(offer);
  for (const coin of bob.fetchXch(sim)) {
    takerSpends.addXch(coin);
  }

  const taker = bob.build(
    clvm,
    takerSpends,
    [...offer.requestedPayments().actions(), Action.fee(1n)],
    Relation.AssertConcurrent,
  );

  const transaction = offer.take(
    new SpendBundle(taker.coinSpends, Signature.infinity()),
  );
  sim.spendCoins(transaction.coinSpends, [alice.pair.sk, bob.pair.sk]);

  t.is(alice.balance(sim, Id.xch()), 50n);
  t.is(bob.balance(sim, Id.xch()), 0n);
  t.is(bob.balance(sim, id), 100n);
});

test("partial offer cat for xch", (t) => {
  const sim = new Simulator();
  const clvm = new Clvm();

  const alice = new Wallet(18n);
  const bob = new Wallet(19n);

  alice.addXch(sim, 100n);
  bob.addXch(sim, 21n);

  const issued = alice.spend(sim, clvm, [Action.singleIssueCat(null, 100n)]);
  const cat = issued.cat(issued.cats()[0])[0];
  const assetId = cat.info.assetId;
  const id = Id.existing(assetId);

  // Alice offers 100 CAT for 50 XCH, which can be partially filled
  const info = PartialOfferInfo.fromAmounts(
    PartialOfferAsset.cat(assetId),
    PartialOfferAsset.xch(),
    alice.puzzleHash,
    100n,
    50n,
  );
  info.minRequestedAmount = 10n;
  info.requiredFee = 1n;

  t.is(info.price.pricePrecision, 2n);
  t.is(info.price.precision, 1n);
  t.is(info.offeredAmount(20n), 40n);
  t.is(info.requestedAmount(40n), 20n);

  const memos = info.creationMemos(clvm);
  const parsedMemos = PartialOfferInfo.parseCreationMemos(memos);
  t.deepEqual(parsedMemos?.makerPuzzleHash, alice.puzzleHash);
  t.true(parsedMemos?.requestedAsset.isXch());

  const makerSpends = new Spends(clvm, alice.puzzleHash);
  makerSpends.addCat(cat);

  const maker = alice.build(clvm, makerSpends, [
    Action.send(id, info.p2PuzzleHash(), 100n, memos),
  ]);

  const madeBundle = PartialOfferBundle.fromMakerSpendBundle(
    clvm,
    new SpendBundle(maker.coinSpends, Signature.infinity()),
    info,
  );

  // The partial offer survives being encoded and decoded
  const encoded = encodePartialOffer(madeBundle.toSpendBundle());
  t.true(encoded.startsWith("partial1"));

  const bundle = PartialOfferBundle.fromSpendBundle(
    clvm,
    decodePartialOffer(encoded),
  );
  const partialOffer = bundle.partialOffer();
  t.is(partialOffer.coin.amount, 100n);
  t.deepEqual(partialOffer.coin.puzzleHash, info.puzzleHash());
  t.deepEqual(partialOffer.info.offeredAsset.assetId(), assetId);
  t.is(partialOffer.info.minRequestedAmount, 10n);
  t.is(partialOffer.info.requiredFee, 1n);
  t.is(partialOffer.info.expiration, null);
  t.is(partialOffer.maxRequestedAmount(), 50n);
  t.throws(() => partialOffer.offeredAmount(5n));

  // Bob pays 20 XCH (and the required fee) for 40 CAT
  const fill = bundle.fill(20n);
  t.is(fill.requestedAmount, 20n);
  t.is(fill.offeredAmount, 40n);
  t.is(fill.requiredFee, 1n);
  t.is(fill.child?.coin.amount, 60n);

  // A replaced offer can carry metadata singleton memos from another allocator.
  const other = new Clvm();
  const foreignRequests = new RequestedPayments(other);
  foreignRequests.addMetadataSingleton(
    assetId,
    new NotarizedPayment(assetId, [new Payment(bob.puzzleHash, 1n, other.alloc([assetId]))]),
  );
  const alteredFill = fill.clone();
  alteredFill.offer = Offer.fromInputSpendBundle(
    other,
    new SpendBundle([], Signature.infinity()),
    foreignRequests,
    new AssetInfo(other),
  );
  t.throws(() => new Spends(clvm, bob.puzzleHash).apply(alteredFill.actions()), {
    message: /different CLVM/,
  });

  const takerSpends = new Spends(clvm, bob.puzzleHash);
  takerSpends.addOfferedCoins(fill.offer);
  for (const coin of bob.fetchXch(sim)) {
    takerSpends.addXch(coin);
  }

  const taker = bob.build(
    clvm,
    takerSpends,
    fill.actions(),
    Relation.AssertConcurrent,
  );

  const transaction = fill.offer.take(
    new SpendBundle(taker.coinSpends, Signature.infinity()),
  );
  sim.spendCoins(transaction.coinSpends, [alice.pair.sk, bob.pair.sk]);

  t.is(alice.balance(sim, Id.xch()), 20n);
  t.is(bob.balance(sim, Id.xch()), 0n);
  t.is(bob.balance(sim, id), 40n);

  // The fill can be parsed from the chain to find the remaining offer coin
  const parentSpend = sim.coinSpend(partialOffer.coin.coinId());
  if (!parentSpend) throw new Error("Partial offer spend not found");

  const puzzle = clvm.deserialize(parentSpend.puzzleReveal).puzzle();
  const solution = clvm.deserialize(parentSpend.solution);

  const parsed = puzzle.parsePartialOffer(parentSpend.coin, solution, null);
  t.is(parsed?.requestedAmount, 20n);

  const child = puzzle.parseChildPartialOffer(parentSpend.coin, solution, null);
  if (!child) throw new Error("Remaining partial offer coin not found");
  t.deepEqual(child.coin.coinId(), fill.child?.coin.coinId());
  t.is(child.maxRequestedAmount(), 30n);

  // Alice claws back the rest
  const clawBackSpend = child.clawBackSpend(
    clvm.standardSpend(
      alice.pair.pk,
      clvm.delegatedSpend([clvm.createCoin(alice.puzzleHash, 60n)]),
    ),
  );
  clvm.spendCoin(child.coin, clawBackSpend);
  sim.spendCoins(clvm.coinSpends(), [alice.pair.sk]);

  t.is(alice.balance(sim, id), 60n);
});

test("offer nft for xch with royalty", (t) => {
  const sim = new Simulator();
  const clvm = new Clvm();

  const alice = new Wallet(16n);
  const bob = new Wallet(17n);
  const carol = new Wallet(18n);

  alice.addXch(sim, 1n);
  bob.addXch(sim, 1030n);

  const minted = alice.spend(sim, clvm, [
    Action.mintNft(
      clvm,
      clvm.nil(),
      Constants.nftMetadataUpdaterDefaultHash(),
      carol.puzzleHash,
      300,
      1n,
    ),
  ]);
  const nft = minted.nft(minted.nfts()[0]);
  const nftId = Id.existing(nft.info.launcherId);

  // Alice offers the NFT for 1000 XCH, revealing the trade price so the royalty is enforced
  const requestedPayments = new RequestedPayments(clvm);
  requestedPayments.addXch(
    new NotarizedPayment(Offer.nonce([nft.coin.coinId()]), [
      new Payment(alice.puzzleHash, 1000n, null),
    ]),
  );
  const assetInfo = new AssetInfo(clvm);
  const tradePrices = payableTradePrices(
    calculateTradePrices(
      calculateTradePriceAmounts(requestedPayments.amounts(), 1),
      assetInfo,
    ),
    300,
  );

  const makerSpends = new Spends(clvm, alice.puzzleHash);
  makerSpends.addNft(nft);
  for (const assertion of requestedPayments.assertions(assetInfo)) {
    makerSpends.addRequiredCondition(assertion);
  }

  const maker = alice.build(
    clvm,
    makerSpends,
    [
      Action.updateNft(nftId, [], new TransferNftById(null, tradePrices)),
      Action.send(nftId, settlementPuzzleHash, 1n),
    ],
    Relation.AssertConcurrent,
  );

  const offer = Offer.fromInputSpendBundle(
    clvm,
    new SpendBundle(maker.coinSpends, Signature.infinity()),
    requestedPayments,
    assetInfo,
  );

  const royalties = offer.requestedRoyalties();
  t.is(royalties.length, 1);
  t.is(royalties[0].basisPoints, 300);
  t.is(offer.requestedRoyaltyAmounts().xch(), 30n);

  // Bob takes the offer and pays the royalty
  const takerSpends = new Spends(clvm, bob.puzzleHash);
  takerSpends.addOfferedCoins(offer);
  for (const coin of bob.fetchXch(sim)) {
    takerSpends.addXch(coin);
  }

  const taker = bob.build(
    clvm,
    takerSpends,
    [
      ...offer.requestedPayments().actions(),
      ...offer.requestedRoyaltyPayments().actions(),
    ],
    Relation.AssertConcurrent,
  );

  const transaction = offer.take(
    new SpendBundle(taker.coinSpends, Signature.infinity()),
  );
  sim.spendCoins(transaction.coinSpends, [alice.pair.sk, bob.pair.sk]);

  const bobNft = taker.outputs.nft(nftId);
  t.true(Buffer.from(bobNft.info.p2PuzzleHash).equals(bob.puzzleHash));
  t.is(alice.balance(sim, Id.xch()), 1000n);
  t.is(carol.balance(sim, Id.xch()), 30n);
  t.is(bob.balance(sim, Id.xch()), 0n);
});

test("bid xch for an nft with royalty", (t) => {
  const sim = new Simulator();
  const clvm = new Clvm();

  const alice = new Wallet(19n);
  const bob = new Wallet(20n);
  const carol = new Wallet(21n);

  alice.addXch(sim, 1030n);
  bob.addXch(sim, 1n);

  const minted = bob.spend(sim, clvm, [
    Action.mintNft(
      clvm,
      clvm.nil(),
      Constants.nftMetadataUpdaterDefaultHash(),
      carol.puzzleHash,
      300,
      1n,
    ),
  ]);
  const nft = minted.nft(minted.nfts()[0]);
  const launcherId = nft.info.launcherId;
  const nftId = Id.existing(launcherId);

  const makerSpends = new Spends(clvm, alice.puzzleHash);
  const coins = alice.fetchXch(sim);
  for (const coin of coins) {
    makerSpends.addXch(coin);
  }

  const requestedPayments = new RequestedPayments(clvm);
  requestedPayments.addNft(
    launcherId,
    new NotarizedPayment(Offer.nonce(coins.map((coin) => coin.coinId())), [
      new Payment(alice.puzzleHash, 1n, null),
    ]),
  );
  const assetInfo = new AssetInfo(clvm);
  assetInfo.insertNft(
    launcherId,
    new NftAssetInfo(
      nft.info.metadata,
      nft.info.metadataUpdaterPuzzleHash,
      nft.info.royaltyPuzzleHash,
      nft.info.royaltyBasisPoints,
    ),
  );
  for (const assertion of requestedPayments.assertions(assetInfo)) {
    makerSpends.addRequiredCondition(assertion);
  }

  const maker = alice.build(
    clvm,
    makerSpends,
    [
      Action.send(Id.xch(), settlementPuzzleHash, 1000n),
      Action.settleRoyalty(clvm, Id.xch(), launcherId, carol.puzzleHash, 30n),
    ],
    Relation.AssertConcurrent,
  );

  const offer = Offer.fromInputSpendBundle(
    clvm,
    new SpendBundle(maker.coinSpends, Signature.infinity()),
    requestedPayments,
    assetInfo,
  );

  t.is(offer.offeredRoyaltyAmounts().xch(), 30n);
  t.is(offer.requestedRoyaltyPayments().xch().length, 0);

  const tradePrices = offer.requestedNftTradePrices(launcherId);
  t.is(tradePrices.length, 1);
  t.is(tradePrices[0].amount, 1000n);
  t.true(tradePrices[0].puzzleHash.equals(settlementPuzzleHash));

  const takerSpends = new Spends(clvm, bob.puzzleHash);
  takerSpends.addOfferedCoins(offer);
  takerSpends.addNft(nft);

  const taker = bob.build(
    clvm,
    takerSpends,
    [
      Action.updateNft(nftId, [], new TransferNftById(null, tradePrices)),
      ...offer.requestedPayments().actions(),
    ],
    Relation.AssertConcurrent,
  );

  const transaction = offer.take(
    new SpendBundle(taker.coinSpends, Signature.infinity()),
  );
  sim.spendCoins(transaction.coinSpends, [alice.pair.sk, bob.pair.sk]);

  t.is(alice.balance(sim, Id.xch()), 0n);
  t.is(bob.balance(sim, Id.xch()), 1000n);
  t.is(carol.balance(sim, Id.xch()), 30n);
});

test("coin announcement relations link spends", (t) => {
  const sim = new Simulator();
  const clvm = new Clvm();

  const alice = new Wallet(19n);
  const bob = new Wallet(20n);

  for (let i = 0; i < 6; i++) {
    alice.addXch(sim, 5n);
  }

  const count = (spends: Spends, relation: Relation) => {
    const deltas = spends.apply([Action.send(Id.xch(), bob.puzzleHash, 3n)]);

    return spends
      .prepare(deltas, relation)
      .pendingSpends()
      .map((spend) => {
        const conditions = spend.conditions();
        return [
          conditions.filter((c) => c.parseCreateCoinAnnouncement()).length,
          conditions.filter((c) => c.parseAssertCoinAnnouncement()).length,
        ];
      });
  };

  const coins = alice.fetchXch(sim);
  const ringCoins = coins.slice(0, 3);
  const hubCoins = coins.slice(3);

  const addAll = (selected: Coin[]) => {
    const spends = new Spends(clvm, alice.puzzleHash);
    for (const coin of selected) {
      spends.addXch(coin);
    }
    return spends;
  };

  t.deepEqual(count(addAll(ringCoins), Relation.CoinAnnouncementRing), [
    [1, 1],
    [1, 1],
    [1, 1],
  ]);
  t.deepEqual(count(addAll(hubCoins), Relation.CoinAnnouncementHub), [
    [1, 0],
    [0, 1],
    [0, 1],
  ]);
  t.deepEqual(count(addAll([coins[0]]), Relation.CoinAnnouncementRing), [
    [0, 0],
  ]);

  alice.finish(
    sim,
    clvm,
    addAll(ringCoins),
    [Action.send(Id.xch(), bob.puzzleHash, 6n)],
    Relation.CoinAnnouncementRing,
  );
  alice.finish(
    sim,
    clvm,
    addAll(hubCoins),
    [Action.send(Id.xch(), bob.puzzleHash, 6n)],
    Relation.CoinAnnouncementHub,
  );

  t.is(bob.balance(sim, Id.xch()), 12n);
  t.is(alice.balance(sim, Id.xch()), 18n);
});

const issueRevocableCat = (
  sim: Simulator,
  clvm: Clvm,
  issuer: Wallet,
  holder: Wallet,
  amount: bigint,
) => {
  const tail = clvm
    .everythingWithSignature()
    .curry([clvm.atom(issuer.pair.pk.toBytes())]);
  const tailSpend = new Spend(tail, clvm.nil());

  issuer.addXch(sim, amount);
  issuer.spend(sim, clvm, [
    Action.issueCat(tailSpend, issuer.puzzleHash, amount),
    Action.send(
      Id.new(0n),
      holder.puzzleHash,
      amount,
      clvm.list([clvm.atom(holder.puzzleHash)]),
    ),
  ]);

  const cats = holder.hintedCats(sim);
  if (cats.length !== 1) throw new Error("Expected a single revocable CAT");

  return { tailSpend, cat: cats[0], id: Id.existing(cats[0].info.assetId) };
};

test("revoke a cat and send it", (t) => {
  const sim = new Simulator();
  const clvm = new Clvm();

  const issuer = new Wallet(21n);
  const bob = new Wallet(22n);
  const carol = new Wallet(23n);

  const { cat, id } = issueRevocableCat(sim, clvm, issuer, bob, 10n);
  t.true(Buffer.from(cat.info.hiddenPuzzleHash!).equals(issuer.puzzleHash));

  const spends = new Spends(clvm, issuer.puzzleHash);
  spends.addCatForRevocation(cat);

  const actions = [
    Action.send(
      id,
      carol.puzzleHash,
      10n,
      clvm.list([clvm.atom(carol.puzzleHash)]),
    ),
  ];

  const pending = spends.prepare(spends.apply(actions)).pendingSpends();
  t.is(pending.length, 1);
  t.true(pending[0].isRevocation());
  t.true(pending[0].p2PuzzleHash().equals(issuer.puzzleHash));
  t.truthy(pending[0].asCat());

  const retry = new Spends(clvm, issuer.puzzleHash);
  retry.addCatForRevocation(cat);
  issuer.finish(sim, clvm, retry, actions);

  // Carol's coin is still revocable by the issuer
  const carolCats = carol.hintedCats(sim);
  t.is(carolCats.length, 1);
  t.is(carolCats[0].coin.amount, 10n);
  t.true(
    Buffer.from(carolCats[0].info.hiddenPuzzleHash!).equals(issuer.puzzleHash),
  );
  t.is(bob.hintedCats(sim).length, 0);
});

test("revoke a cat and melt it", (t) => {
  const sim = new Simulator();
  const clvm = new Clvm();

  const issuer = new Wallet(24n);
  const bob = new Wallet(25n);

  const { tailSpend, cat, id } = issueRevocableCat(sim, clvm, issuer, bob, 10n);

  issuer.addXch(sim, 0n);

  const melt = [Action.runTail(id, tailSpend, new Delta(0n, 10n))];

  // The TAIL isn't run by the revocation spend, since Bob could spend his coin instead and consume the TAIL's
  // message without running it. It's run by a child of the revoked coin, which the issuer controls with both paths.
  const preview = new Spends(clvm, issuer.puzzleHash);
  preview.addCatForRevocation(cat);
  for (const coin of issuer.fetchXch(sim)) {
    preview.addXch(coin);
  }

  const runsTail = (spend: PendingSpend) =>
    spend.conditions().some((condition) => condition.parseRunCatTail());

  const pendingCats = preview
    .prepare(preview.apply(melt))
    .pendingSpends()
    .filter((spend) => spend.asCat());
  t.is(pendingCats.length, 2);

  const revocation = pendingCats.find((spend) => spend.isRevocation())!;
  t.true(revocation.coin().coinId().equals(cat.coin.coinId()));
  t.false(runsTail(revocation));

  const child = pendingCats.find((spend) => !spend.isRevocation())!;
  t.true(runsTail(child));
  t.true(child.coin().parentCoinInfo.equals(cat.coin.coinId()));
  t.true(child.p2PuzzleHash().equals(issuer.puzzleHash));
  t.true(
    Buffer.from(child.asCat()!.info.hiddenPuzzleHash!).equals(
      issuer.puzzleHash,
    ),
  );

  const spends = new Spends(clvm, issuer.puzzleHash);
  spends.addCatForRevocation(cat);
  for (const coin of issuer.fetchXch(sim)) {
    spends.addXch(coin);
  }

  issuer.finish(sim, clvm, spends, melt, Relation.AssertConcurrent);

  t.is(issuer.balance(sim, Id.xch()), 10n);
  t.is(bob.hintedCats(sim).length, 0);
  t.is(issuer.hintedCats(sim).length, 0);
});

test("revoke a cat without actions returns it as revocable change", (t) => {
  const sim = new Simulator();
  const clvm = new Clvm();

  const issuer = new Wallet(26n);
  const bob = new Wallet(27n);

  const { cat } = issueRevocableCat(sim, clvm, issuer, bob, 10n);

  const spends = new Spends(clvm, issuer.puzzleHash);
  spends.addCatForRevocation(cat);
  issuer.finish(sim, clvm, spends, []);

  const issuerCats = issuer.hintedCats(sim);
  t.is(issuerCats.length, 1);
  t.is(issuerCats[0].coin.amount, 10n);
  t.true(
    Buffer.from(issuerCats[0].info.p2PuzzleHash).equals(issuer.puzzleHash),
  );
  t.true(
    Buffer.from(issuerCats[0].info.hiddenPuzzleHash!).equals(issuer.puzzleHash),
  );
  t.is(bob.hintedCats(sim).length, 0);

  // A CAT without a revocation layer can't be revoked
  issuer.addXch(sim, 1n);
  const normal = issuer.spend(sim, clvm, [Action.singleIssueCat(null, 1n)]);
  const spends2 = new Spends(clvm, issuer.puzzleHash);
  t.throws(() => spends2.addCatForRevocation(normal.cat(normal.cats()[0])[0]));
});

test("unplaced conditions are returned instead of an intermediate coin", (t) => {
  const sim = new Simulator();
  const clvm = new Clvm();

  const alice = new Wallet(12n);
  alice.addXch(sim, 5n);
  const aliceCoin = alice.fetchXch(sim)[0];

  // Only a settlement coin is spent, so nothing in the spends can emit conditions
  const settlement = sim.newCoin(settlementPuzzleHash, 10n);

  const spends = new Spends(clvm, alice.puzzleHash);
  spends.addXch(settlement);
  spends.returnUnplacedConditions();

  const deltas = spends.apply([Action.fee(1n)]);
  const finished = spends.prepare(deltas);

  t.is(finished.pendingSpends().length, 0);

  // The change assertion and the reserved fee are returned for another spend to emit
  const unplaced = finished.unplacedConditions();
  t.is(unplaced.length, 2);
  t.truthy(
    unplaced.some((condition) => condition.parseAssertPuzzleAnnouncement()),
  );
  t.is(
    unplaced.find((condition) => condition.parseReserveFee())?.parseReserveFee()
      ?.amount,
    1n,
  );

  finished.spend();

  clvm.spendCoin(
    aliceCoin,
    clvm.standardSpend(
      alice.pair.pk,
      clvm.delegatedSpend([
        ...unplaced,
        clvm.createCoin(alice.puzzleHash, aliceCoin.amount, null),
      ]),
    ),
  );

  sim.spendCoins(clvm.coinSpends(), [alice.pair.sk]);

  t.is(alice.balance(sim, Id.xch()), 14n);
});

test("transaction conditions are returned even when a spend could emit them", (t) => {
  const sim = new Simulator();
  const clvm = new Clvm();

  const alice = new Wallet(13n);
  alice.addXch(sim, 5n);
  alice.addXch(sim, 7n);
  const [coin, externalCoin] = alice.fetchXch(sim);

  const settlement = sim.newCoin(settlementPuzzleHash, 10n);

  const spends = new Spends(clvm, alice.puzzleHash);
  spends.addXch(settlement);
  spends.addXch(coin);
  spends.addRequiredCondition(clvm.assertConcurrentSpend(settlement.coinId()));
  spends.addOptionalCondition(clvm.assertHeightRelative(0));
  spends.returnTransactionConditions();

  const deltas = spends.apply([Action.fee(1n)]);
  const finished = spends.prepare(deltas);

  // The payment assertion, the optional condition and the fee are returned
  const unplaced = finished.unplacedConditions();
  t.is(unplaced.length, 3);
  t.truthy(
    unplaced.some((condition) => condition.parseAssertPuzzleAnnouncement()),
  );
  t.truthy(unplaced.some((condition) => condition.parseAssertHeightRelative()));
  t.is(
    unplaced.find((condition) => condition.parseReserveFee())?.parseReserveFee()
      ?.amount,
    1n,
  );

  // The required condition stays on the coin spend
  const pending = finished.pendingSpends();
  t.is(pending.length, 1);
  const conditions = pending[0].conditions();
  t.truthy(
    conditions.some((condition) => condition.parseAssertConcurrentSpend()),
  );
  t.falsy(conditions.some((condition) => condition.parseReserveFee()));
  t.falsy(
    conditions.some((condition) => condition.parseAssertPuzzleAnnouncement()),
  );

  for (const spend of pending) {
    finished.insert(
      spend.coin().coinId(),
      clvm.standardSpend(
        alice.pair.pk,
        clvm.delegatedSpend(spend.conditions()),
      ),
    );
  }

  finished.spend();

  // Another spend emits the returned conditions
  clvm.spendCoin(
    externalCoin,
    clvm.standardSpend(
      alice.pair.pk,
      clvm.delegatedSpend([
        ...unplaced,
        clvm.createCoin(alice.puzzleHash, externalCoin.amount, null),
      ]),
    ),
  );

  sim.spendCoins(clvm.coinSpends(), [alice.pair.sk]);

  t.is(alice.balance(sim, Id.xch()), 21n);
});

// A mainnet height before the 3.0 hard fork.
const FEE_HEIGHT = 9_500_000;

// Builds the transaction with `applyWithFee`, signs it, and takes its coin spends out of the Clvm.
function buildWithFee(
  clvm: Clvm,
  wallet: Wallet,
  spends: Spends,
  actions: Action[],
  xchCoins: Coin[],
  fee: bigint,
): { outputs: Outputs; coinSpends: CoinSpend[] } {
  const finished = spends.applyWithFee(actions, xchCoins, fee);

  for (const spend of finished.pendingSpends()) {
    finished.insert(
      spend.coin().coinId(),
      clvm.standardSpend(
        wallet.pair.pk,
        clvm.delegatedSpend(spend.conditions()),
      ),
    );
  }

  const outputs = finished.spend();

  // Taking the coin spends clears them from the Clvm, so the next attempt starts from the same state
  return { outputs, coinSpends: clvm.coinSpends() };
}

function serializeCoinSpends(coinSpends: CoinSpend[]): string[] {
  return coinSpends.map((cs) =>
    [
      Buffer.from(cs.coin.coinId()).toString("hex"),
      Buffer.from(cs.puzzleReveal).toString("hex"),
      Buffer.from(cs.solution).toString("hex"),
    ].join(":"),
  );
}

test("apply with the minimum fee selects a coin for the fee", (t) => {
  const sim = new Simulator();
  const clvm = new Clvm();

  const alice = new Wallet(0n);
  const bob = new Wallet(1n);

  // The first coin covers the payment exactly, so the fee needs the second one
  alice.addXch(sim, 1000n);
  alice.addXch(sim, 1_000_000_000_000n);
  const xchCoins = alice.fetchXch(sim);
  const feeCoin = xchCoins.find((coin) => coin.amount === 1_000_000_000_000n)!;

  const spends = new Spends(clvm, alice.puzzleHash);
  const actions = [Action.send(Id.xch(), bob.puzzleHash, 1000n)];

  // Raise the fee to cover the cost of the previous attempt until it covers its own cost. Since
  // `applyWithFee` doesn't consume the spends, the same spends can be used for every attempt.
  let fee = 0n;
  let tx: { outputs: Outputs; coinSpends: CoinSpend[] } | undefined;
  let cost = 0n;

  for (let attempt = 0; attempt < 8; attempt++) {
    tx = buildWithFee(clvm, alice, spends, actions, xchCoins, fee);
    cost = spendBundleCost(
      tx.coinSpends,
      ConsensusConstants.mainnet(),
      FEE_HEIGHT,
    );
    const needed = recommendedFee(cost);

    if (fee >= needed) break;

    fee = needed;
    tx = undefined;
  }

  if (!tx) throw new Error("The fee didn't converge");

  t.true(fee > 0n);
  t.is(fee, minimumFee(cost));
  t.is(tx.outputs.fee(), fee);
  t.true(tx.coinSpends.some((cs) => cs.coin.coinId().equals(feeCoin.coinId())));

  // The same fee rebuilds the same transaction
  const rebuilt = buildWithFee(clvm, alice, spends, actions, xchCoins, fee);
  t.deepEqual(
    serializeCoinSpends(rebuilt.coinSpends),
    serializeCoinSpends(tx.coinSpends),
  );

  sim.spendCoins(tx.coinSpends, [alice.pair.sk]);

  t.is(bob.balance(sim, Id.xch()), 1000n);
  t.is(alice.balance(sim, Id.xch()), 1_000_000_000_000n - fee);
});

test("apply with fee rejects insufficient funds for the fee", (t) => {
  const sim = new Simulator();
  const clvm = new Clvm();

  const alice = new Wallet(0n);
  const bob = new Wallet(1n);

  alice.addXch(sim, 1000n);
  const xchCoins = alice.fetchXch(sim);

  const spends = new Spends(clvm, alice.puzzleHash);
  const actions = [Action.send(Id.xch(), bob.puzzleHash, 1000n)];

  // A failed coin selection doesn't drop coin spends that were already in the Clvm
  const other = new Wallet(2n);
  other.addXch(sim, 1n);
  const [otherCoin] = other.fetchXch(sim);
  clvm.spendStandardCoin(
    otherCoin,
    other.pair.pk,
    clvm.delegatedSpend([clvm.createCoin(other.puzzleHash, 1n, null)]),
  );

  // The payment alone is covered, but not the fee
  t.notThrows(() => spends.applyWithFee(actions, xchCoins, 0n));
  t.is(clvm.coinSpends().length, 1);

  clvm.spendStandardCoin(
    otherCoin,
    other.pair.pk,
    clvm.delegatedSpend([clvm.createCoin(other.puzzleHash, 1n, null)]),
  );

  t.throws(() => spends.applyWithFee(actions, xchCoins, 1n));

  const coinSpends = clvm.coinSpends();
  t.is(coinSpends.length, 1);
  t.true(coinSpends[0].coin.coinId().equals(otherCoin.coinId()));
});

test("a failed spend leaves the coin spends as they were", (t) => {
  const sim = new Simulator();
  const clvm = new Clvm();

  const alice = new Wallet(0n);
  const bob = new Wallet(1n);

  // The payment needs both of Alice's coins
  alice.addXch(sim, 600n);
  alice.addXch(sim, 600n);
  bob.addXch(sim, 1n);
  const [bobCoin] = bob.fetchXch(sim);

  clvm.spendStandardCoin(
    bobCoin,
    bob.pair.pk,
    clvm.delegatedSpend([clvm.createCoin(bob.puzzleHash, 1n, null)]),
  );

  const spends = new Spends(clvm, alice.puzzleHash);
  const finished = spends.applyWithFee(
    [Action.send(Id.xch(), bob.puzzleHash, 1000n)],
    alice.fetchXch(sim),
    0n,
  );

  const pending = finished.pendingSpends();
  t.is(pending.length, 2);

  // Only the first pending spend is given a p2 spend, so spending the second one fails after the
  // first coin spend has already been added to the Clvm
  finished.insert(
    pending[0].coin().coinId(),
    clvm.standardSpend(
      alice.pair.pk,
      clvm.delegatedSpend(pending[0].conditions()),
    ),
  );

  t.throws(() => finished.spend());

  const coinSpends = clvm.coinSpends();
  t.is(coinSpends.length, 1);
  t.true(coinSpends[0].coin.coinId().equals(bobCoin.coinId()));
});
