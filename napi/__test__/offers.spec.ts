import test from "ava";
import { readFileSync } from "node:fs";

import {
  Action,
  Id,
  AssetInfo,
  CatAssetInfo,
  Clvm,
  MetadataSingletonAssetInfo,
  NftAssetInfo,
  NotarizedPayment,
  Offer,
  OptionAssetInfo,
  Payment,
  RequestedPayments,
  Reveals,
  Signature,
  SpendBundle,
  Spends,
  decodeOffer,
  parseVaultTransaction,
} from "../index.js";

const testData = (name: string) =>
  readFileSync(
    new URL(
      `../../crates/chia-sdk-driver/src/offers/test_data/${name}.offer`,
      import.meta.url,
    ),
    "utf8",
  ).trim();

test("round trips asset info", (t) => {
  const clvm = new Clvm();
  const assetInfo = new AssetInfo(clvm);

  const assetId = Buffer.alloc(32, 1);
  const launcherId = Buffer.alloc(32, 2);
  const optionId = Buffer.alloc(32, 3);

  assetInfo.insertCat(assetId, new CatAssetInfo(Buffer.alloc(32, 4)));
  assetInfo.insertNft(
    launcherId,
    new NftAssetInfo(
      clvm.list([clvm.int(1n)]),
      Buffer.alloc(32, 5),
      Buffer.alloc(32, 6),
      300,
    ),
  );
  assetInfo.insertOption(
    optionId,
    new OptionAssetInfo(Buffer.alloc(32, 7), Buffer.alloc(32, 8)),
  );

  t.deepEqual(assetInfo.catAssetIds(), [assetId]);
  t.deepEqual(assetInfo.nftLauncherIds(), [launcherId]);
  t.deepEqual(assetInfo.optionLauncherIds(), [optionId]);

  t.deepEqual(assetInfo.cat(assetId)?.hiddenPuzzleHash, Buffer.alloc(32, 4));

  const nft = assetInfo.nft(launcherId);
  t.deepEqual(nft?.metadata.treeHash(), clvm.list([clvm.int(1n)]).treeHash());
  t.deepEqual(nft?.metadataUpdaterPuzzleHash, Buffer.alloc(32, 5));
  t.deepEqual(nft?.royaltyPuzzleHash, Buffer.alloc(32, 6));
  t.is(nft?.royaltyBasisPoints, 300);

  const option = assetInfo.option(optionId);
  t.deepEqual(option?.underlyingCoinId, Buffer.alloc(32, 7));
  t.deepEqual(option?.underlyingDelegatedPuzzleHash, Buffer.alloc(32, 8));

  t.is(assetInfo.cat(launcherId), null);
  t.is(assetInfo.nft(assetId), null);
  t.is(assetInfo.option(assetId), null);
});

test("round trips metadata singleton asset info and payments", (t) => {
  const clvm = new Clvm();
  const assetInfo = new AssetInfo(clvm);
  const requestedPayments = new RequestedPayments(clvm);

  const launcherId = Buffer.alloc(32, 1);
  const metadata = clvm.pair(clvm.atom(Buffer.alloc(32, 2)), clvm.nil());

  assetInfo.insertMetadataSingleton(
    launcherId,
    new MetadataSingletonAssetInfo(metadata, Buffer.alloc(32, 3)),
  );
  requestedPayments.addMetadataSingleton(
    launcherId,
    new NotarizedPayment(Buffer.alloc(32, 4), [
      new Payment(Buffer.alloc(32, 5), 1n),
    ]),
  );

  const other = new Clvm();
  const empty = new SpendBundle([], Signature.infinity());
  const foreign = { message: /different CLVM/ };
  t.throws(
    () => Offer.fromInputSpendBundle(other, empty, new RequestedPayments(other), assetInfo),
    foreign,
  );
  t.throws(
    () => Offer.fromInputSpendBundle(other, empty, requestedPayments, new AssetInfo(other)),
    foreign,
  );
  t.throws(() => new RequestedPayments(other).assertions(assetInfo), foreign);

  t.deepEqual(assetInfo.metadataSingletonLauncherIds(), [launcherId]);
  t.deepEqual(assetInfo.nftLauncherIds(), []);

  const info = assetInfo.metadataSingleton(launcherId);
  t.deepEqual(info?.metadata.treeHash(), metadata.treeHash());
  t.deepEqual(info?.metadataUpdaterPuzzleHash, Buffer.alloc(32, 3));
  t.is(assetInfo.metadataSingleton(Buffer.alloc(32, 9)), null);

  t.deepEqual(requestedPayments.metadataSingletonLauncherIds(), [launcherId]);
  const payments = requestedPayments.metadataSingletons(launcherId);
  t.is(payments.length, 1);
  t.deepEqual(payments[0].payments[0].puzzleHash, Buffer.alloc(32, 5));

  // The payment can be asserted, since the asset info has the singleton's puzzle
  t.is(requestedPayments.assertions(assetInfo).length, 1);
});

test("parses the reference wallet's NFT0 and DataLayer offers", (t) => {
  const clvm = new Clvm();

  const nft0 = Buffer.from(
    "7f4ebb4bc798bad38da9fe663447920a5695e9718b1cc80ad41340d3478a583f",
    "hex",
  );
  const nft0ForXch = Offer.fromSpendBundle(
    clvm,
    decodeOffer(testData("nft0_for_xch")),
  );
  const foreignSpends = new Spends(new Clvm(), Buffer.alloc(32));
  t.throws(() => foreignSpends.addOfferedCoins(nft0ForXch), { message: /different CLVM/ });
  const localSpends = new Spends(clvm, Buffer.alloc(32));
  localSpends.addOfferedCoins(nft0ForXch);
  t.deepEqual(localSpends.p2PuzzleHashes(), [Buffer.alloc(32), clvm.settlementPayment().treeHash()]);
  t.deepEqual(localSpends.nonSettlementCoinIds(), []);
  const other = new Clvm();
  const requests = new RequestedPayments(other);
  const memo = other.alloc([nft0]);
  const payment = new NotarizedPayment(nft0, [new Payment(nft0, 1n, memo)]);
  requests.addMetadataSingleton(nft0, payment);
  for (const actions of [
    requests.actions(),
    [Action.settle(Id.existing(nft0), payment)],
    [Action.send(Id.existing(nft0), nft0, 1n, memo)],
  ]) {
    t.throws(() => localSpends.apply(actions), { message: /different CLVM/ });
    t.throws(() => localSpends.applyWithFee(actions, [], 0n), { message: /different CLVM/ });
  }
  t.deepEqual(nft0ForXch.offeredMetadataSingletonLauncherIds(), [nft0]);
  t.deepEqual(nft0ForXch.offeredNftLauncherIds(), []);
  t.deepEqual(nft0ForXch.arbitrage().requested.metadataSingletons, [nft0]);
  t.is(nft0ForXch.arbitrage().offered.amounts.xch(), 100n);

  const store = Buffer.from(
    "7df7c527a4ef48a3fb1cb9913caf7dbabce75a9109cc2ae0dcb7a78f55699f60",
    "hex",
  );
  const dlForDl = Offer.fromSpendBundle(
    clvm,
    decodeOffer(testData("dl_for_dl")),
  );
  t.deepEqual(dlForDl.offeredMetadataSingletonLauncherIds(), []);
  t.deepEqual(dlForDl.arbitrage().offered.metadataSingletons, [store]);
  t.deepEqual(
    dlForDl.requestedPayments().metadataSingletonLauncherIds(),
    [store],
  );
  t.deepEqual(dlForDl.assetInfo().metadataSingletonLauncherIds(), [store]);
});

test("refuses requested singleton payments with an even amount", (t) => {
  const clvm = new Clvm();

  const launcherId = Buffer.alloc(32, 1);
  const custodyHash = Buffer.alloc(32, 2);

  const assetInfo = new AssetInfo(clvm);
  assetInfo.insertNft(
    launcherId,
    new NftAssetInfo(clvm.nil(), Buffer.alloc(32, 3), Buffer.alloc(32, 4), 300),
  );

  const request = (amount: bigint) => {
    const requestedPayments = new RequestedPayments(clvm);
    requestedPayments.addNft(
      launcherId,
      new NotarizedPayment(Buffer.alloc(32, 5), [
        new Payment(Buffer.alloc(32, 6), amount),
      ]),
    );

    const spendBundle = Offer.fromInputSpendBundle(
      clvm,
      new SpendBundle([], Signature.infinity()),
      requestedPayments,
      assetInfo,
    ).toSpendBundle();

    const delegatedSpend = clvm.delegatedSpend([
      clvm.createCoin(custodyHash, 1n, null),
      ...requestedPayments.assertions(assetInfo),
    ]);

    return {
      offer: () => Offer.fromSpendBundle(clvm, spendBundle),
      transaction: () =>
        parseVaultTransaction(
          clvm,
          Reveals.fromCoinSpends(clvm, spendBundle.coinSpends),
          Buffer.alloc(32, 7),
          delegatedSpend,
        ),
    };
  };

  const odd = request(1n);
  t.deepEqual(odd.offer().arbitrage().offered.nfts, [launcherId]);
  const [payment] = odd.transaction().assertedPayments;
  t.deepEqual(payment.asset.asNft()?.launcherId, launcherId);

  // An NFT's settlement coin pays even amounts in XCH, rather than paying the NFT
  const even = request(2n);
  t.throws(even.offer, { message: /one odd amount/ });
  t.throws(even.transaction, { message: /one odd amount/ });
});
