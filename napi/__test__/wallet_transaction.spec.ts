import test from "ava";

import {
  AggSigConstants,
  Action, Constants, Id, OptionType, Relation, Spends, TransferNftById,
  ClearSigningLimits,
  Clvm,
  parseWalletTransaction,
  Reveals,
  Simulator,
  Spend,
  SpendBundle,
} from "../index.js";

test("only wallet signatures commit outputs and fees", (t) => {
  const sim = new Simulator();
  const clvm = new Clvm();
  const alice = sim.bls(100n);
  const bob = sim.bls(0n);
  clvm.spendCoin(
    alice.coin,
    clvm.standardSpend(
      alice.pk,
      clvm.delegatedSpend([
        clvm.createCoin(bob.puzzleHash, 70n, null),
        clvm.createCoin(alice.puzzleHash, 20n, null),
        clvm.reserveFee(4n),
      ]),
    ),
  );
  const spends = clvm.coinSpends();
  const constants = AggSigConstants.testnet11();
  const parse = (sign = true, reveals = new Reveals(clvm)) =>
    parseWalletTransaction(
      clvm, spends, constants, sign ? [alice.pk] : [], [alice.puzzleHash], reveals,
    );

  const preview = parse(false);
  t.is(preview.previewSpends.length, 1);
  t.is(preview.previewSpends[0].signingMessage, null);
  t.is(preview.committedSpends.length, 0);
  t.is(preview.assetFlows.length, 0);
  t.is(preview.reservedFee, 0n);
  t.is(preview.bundleFee, 10n);

  const tx = parse();
  const [spend] = tx.committedSpends;
  t.deepEqual(spend.asset.coin().coinId(), alice.coin.coinId());
  t.deepEqual(spend.signingKey?.toBytes(), alice.pk.toBytes());
  t.deepEqual(spend.signingMessage, clvm.requiredSignatures(spends, constants).bls[0].message());
  t.deepEqual(tx.changeCoinIds, [spend.children[1].asset.coin().coinId()]);
  t.is(tx.assetFlows[0].unaccountedAmount, 6n);
  t.is(tx.reservedFee, 4n);
  t.is(tx.bundleFee, 10n);
  t.deepEqual(tx.unsupportedSigningCoinIds, []);
  t.throws(() => parse(true, Reveals.withLimits(clvm, new ClearSigningLimits(0n, 1n, 10000n))));
  t.throws(() => parse(true, new Reveals(new Clvm())), { message: /different CLVM context/ });
  sim.newTransaction(new SpendBundle(spends, alice.sk.sign(spend.signingMessage!)));
});

test("unrecognized inputs only block signing for requested keys", (t) => {
  const sim = new Simulator();
  const clvm = new Clvm();
  const alice = sim.bls(10n);
  const bob = sim.bls(0n);
  clvm.spendStandardCoin(alice.coin, alice.pk, clvm.delegatedSpend([]));
  const puzzle = clvm.int(1n);
  const coin = sim.newCoin(puzzle.treeHash(), 1n);
  clvm.spendCoin(coin, new Spend(puzzle, clvm.list([clvm.aggSigParent(bob.pk, Buffer.from([1]))])));
  const spends = clvm.coinSpends();
  for (const both of [false, true]) {
    const tx = parseWalletTransaction(
      clvm, spends, sim.aggSigConstants(), both ? [alice.pk, bob.pk] : [alice.pk], [], new Reveals(clvm),
    );
    t.deepEqual(tx.unsupportedCoinIds, [coin.coinId()]);
    t.deepEqual(tx.unsupportedSigningCoinIds, both ? [coin.coinId()] : []);
    t.is(tx.committedSpends.length, 1);
  }
});

for (const did of [true, false]) {
  test(`wallet launch verifies ${did ? "DID" : "CAT"} and excludes intermediates`, (t) => {
    const sim = new Simulator();
    const clvm = new Clvm();
    const alice = sim.bls(1000n);
    const spends = new Spends(clvm, alice.puzzleHash);
    spends.addXch(alice.coin);
    const prepared = spends.prepare(
      spends.apply([Action.fee(10n), did ? Action.createEmptyDid() : Action.singleIssueCat(null, 100n)]),
      Relation.AssertConcurrent,
    );
    for (const spend of prepared.pendingSpends()) {
      prepared.insert(spend.coin().coinId(), clvm.standardSpend(alice.pk, clvm.delegatedSpend(spend.conditions())));
    }
    const outputs = prepared.spend();
    const bundle = clvm.coinSpends();
    const parse = (trusted: Buffer[]) => parseWalletTransaction(
      clvm, bundle, sim.aggSigConstants(), [alice.pk], trusted, new Reveals(clvm),
    );
    t.throws(() => parse([]));
    const tx = parse([alice.puzzleHash]);
    t.is(tx.committedSpends.length, 2);
    t.deepEqual(tx.unsupportedCoinIds, []);
    t.deepEqual(tx.unsupportedSigningCoinIds, []);
    t.is(tx.reservedFee, 10n);
    t.is(tx.bundleFee, 10n);
    const flow = tx.assetFlows.find((f) => !f.asset.isXch())!;
    t.is(flow.issuedAmount, did ? 1n : 100n);
    t.is(flow.outputAmount, flow.issuedAmount);
    t.true(tx.assetFlows.every((f) => f.unaccountedAmount === 0n));
    if (did) {
      const minted = outputs.did(outputs.dids()[0]);
      const eve = tx.committedSpends.find((s) => s.asset.asDid() !== null)!;
      t.deepEqual(tx.didLauncherIds, [minted.info.launcherId]);
      t.deepEqual(flow.asset.asDid(), minted.info.launcherId);
      t.deepEqual(eve.children[0].asset.asDid()?.coin.coinId(), minted.coin.coinId());
    } else {
      t.deepEqual(tx.didLauncherIds, []);
      t.deepEqual(flow.asset.asCat()?.assetId, outputs.cat(outputs.cats()[0])[0].info.assetId);
    }
    sim.spendCoins(bundle, [alice.sk]);
  });
}

test("a DID mint identifies the issuer and consumed NFT launcher", (t) => {
  const sim = new Simulator();
  const clvm = new Clvm();
  const alice = sim.bls(100n);
  const spend = (inputs: Spends, actions: Action[]) => {
    const prepared = inputs.prepare(inputs.apply(actions), Relation.AssertConcurrent);
    for (const s of prepared.pendingSpends()) {
      prepared.insert(s.coin().coinId(), clvm.standardSpend(alice.pk, clvm.delegatedSpend(s.conditions())));
    }
    return prepared.spend();
  };
  const creation = new Spends(clvm, alice.puzzleHash);
  creation.addXch(alice.coin);
  const outputs = spend(creation, [Action.createEmptyDid()]);
  sim.spendCoins(clvm.coinSpends(), [alice.sk]);
  const did = outputs.did(Id.new(0n));
  const id = Id.existing(did.info.launcherId);
  const mint = new Spends(clvm, alice.puzzleHash);
  mint.addDid(did);
  mint.addXch(outputs.xch()[0]);
  const minted = spend(mint, [
    Action.mintNft(clvm, clvm.nil(), Constants.nftMetadataUpdaterDefaultHash(), alice.puzzleHash, 250, 1n, id),
    Action.updateNft(Id.new(0n), [], new TransferNftById(id, [])),
    Action.fee(7n),
  ]);
  const nft = minted.nft(Id.new(0n));
  const bundle = clvm.coinSpends();
  const parse = (spends: typeof bundle) => parseWalletTransaction(
    clvm, spends, sim.aggSigConstants(), [alice.pk], [alice.puzzleHash], new Reveals(clvm),
  );
  const tx = parse(bundle);
  t.deepEqual(tx.unsupportedCoinIds, []);
  t.deepEqual(tx.unmatchedAssertions, []);
  t.is(tx.didNftMints.length, 1);
  t.deepEqual(tx.didNftMints[0].didLauncherId, did.info.launcherId);
  t.deepEqual(tx.didNftMints[0].nftLauncherId, nft.info.launcherId);
  const parsed = tx.committedSpends
    .flatMap((spend) => spend.children)
    .map((child) => child.asset.asNft())
    .find((child) => child !== null)!;
  t.deepEqual(parsed.info.currentOwner, did.info.launcherId);
  t.deepEqual(parsed.info.p2PuzzleHash, alice.puzzleHash);
  t.deepEqual(parsed.coin.coinId(), nft.coin.coinId());
  t.is(tx.reservedFee, 7n);
  t.throws(() => parse(bundle.filter((s) => !s.coin.coinId().equals(nft.info.launcherId))));
  sim.spendCoins(bundle, [alice.sk]);
});

test("an option launch binds its creator, exact strike and backing coin", (t) => {
  const sim = new Simulator();
  const clvm = new Clvm();
  const alice = sim.bls(108n);
  const spends = new Spends(clvm, alice.puzzleHash);
  spends.addXch(alice.coin);
  const strike = OptionType.cat(Buffer.alloc(32, 7), 10n);
  const prepared = spends.prepare(
    spends.apply([Action.fee(7n), Action.mintOption(alice.puzzleHash, 1000n, Id.xch(), 100n, strike, 1n)]),
    Relation.AssertConcurrent,
  );
  for (const spend of prepared.pendingSpends()) {
    prepared.insert(spend.coin().coinId(), clvm.standardSpend(alice.pk, clvm.delegatedSpend(spend.conditions())));
  }
  const outputs = prepared.spend();
  const option = outputs.option(outputs.options()[0]);
  const bundle = clvm.coinSpends();
  const tx = parseWalletTransaction(clvm, bundle, sim.aggSigConstants(), [alice.pk], [alice.puzzleHash], new Reveals(clvm));
  t.is(tx.reservedFee, 7n);
  t.deepEqual(tx.changeCoinIds, [option.coin.coinId()]);
  t.is(tx.optionBackings.length, 1);
  const [backing] = tx.optionBackings;
  t.true(backing.minted);
  t.deepEqual(backing.terms.launcherId, option.info.launcherId);
  t.deepEqual(backing.terms.creatorPuzzleHash, alice.puzzleHash);
  t.deepEqual(backing.coin.coinId(), option.info.underlyingCoinId);
  t.deepEqual(backing.coin.puzzleHash, backing.terms.puzzleHash());
  t.is(backing.terms.seconds, 1000n);
  t.is(backing.terms.strikeType.toCat()?.amount, 10n);
  t.is(backing.coin.amount, 100n);
  const asset = tx.assetFlows.find((flow) => flow.asset.asOption())!.asset.asOption()!;
  t.deepEqual(asset.underlyingDelegatedPuzzleHash, backing.terms.delegatedPuzzleHash());
  const eve = tx.committedSpends.find((s) => s.asset.asOption())!;
  t.deepEqual(eve.children[0].asset.asOption()?.coin.coinId(), option.coin.coinId());
  const reveals = new Reveals(clvm);
  reveals.revealOptionBacking(backing.terms, backing.coin, null, null);
  t.throws(() => reveals.revealOptionBacking(backing.terms, alice.coin, null, null));
  sim.spendCoins(bundle, [alice.sk]);
});
