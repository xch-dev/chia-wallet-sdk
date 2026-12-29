import test from "ava";

import {
  BlockRecord,
  Foliage,
  FoliageBlockData,
  FoliageTransactionBlock,
  FullBlock,
  PoolTarget,
  ProofOfSpace,
  PublicKey,
  RewardChainBlock,
  SecretKey,
  Signature,
  SubEpochSummary,
  TransactionsInfo,
  VdfInfo,
  VdfProof,
} from "../index.js";

const hash = Buffer.alloc(32, 42);
const output = Buffer.alloc(100);
const key = SecretKey.fromSeed(hash);

const proofOfSpace = (poolKey?: PublicKey) =>
  new ProofOfSpace(hash, poolKey, hash, key.publicKey(), 0, 0, 0, 0, 32, hash);
const foliageData = (signature?: Signature) =>
  new FoliageBlockData(hash, new PoolTarget(hash, 0), signature, hash, hash);

test("proof and foliage keep independent optional keys and signatures", (t) => {
  t.is(proofOfSpace().poolPublicKey, null);
  const space = proofOfSpace(key.publicKey());
  const copy = space.clone();
  space.poolPublicKey = PublicKey.infinity();
  t.true(space.poolPublicKey!.isInfinity());
  space.poolPublicKey = null;
  t.is(space.poolPublicKey, null);
  t.deepEqual(space.poolContractPuzzleHash, hash);
  t.deepEqual(copy.poolPublicKey!.toBytes(), key.publicKey().toBytes());

  const pool = key.sign(hash);
  const transaction = key.sign(output);
  t.is(foliageData().poolSignature, null);
  const blockData = foliageData(pool);
  const foliage = (signature?: Signature) =>
    new Foliage(hash, hash, blockData, Signature.infinity(), hash, signature);
  t.is(foliage().foliageTransactionBlockSignature, null);
  const block = foliage(transaction);
  const original = block.clone();
  blockData.poolSignature = transaction;
  block.foliageTransactionBlockSignature = pool;
  t.deepEqual(blockData.poolSignature!.toBytes(), transaction.toBytes());
  t.deepEqual(
    block.foliageTransactionBlockSignature!.toBytes(),
    pool.toBytes(),
  );
  blockData.poolSignature = undefined;
  block.foliageTransactionBlockSignature = null;
  t.is(blockData.poolSignature, null);
  t.is(block.foliageTransactionBlockSignature, null);
  t.deepEqual(
    original.foliageBlockData.poolSignature!.toBytes(),
    pool.toBytes(),
  );
  t.deepEqual(
    original.foliageTransactionBlockSignature!.toBytes(),
    transaction.toBytes(),
  );
});

test("full block transaction fields can be replaced and cleared separately", (t) => {
  const signature = Signature.infinity();
  const vdf = new VdfInfo(hash, 1n, output);
  const reward = new RewardChainBlock(
    1n,
    1,
    1n,
    0,
    hash,
    proofOfSpace(),
    null,
    signature,
    vdf,
    null,
    signature,
    vdf,
    null,
    null,
    true,
  );
  const proof = new VdfProof(0, hash, false);
  const foliage = new Foliage(hash, hash, foliageData(), signature);
  const tx = (time: bigint) =>
    new FoliageTransactionBlock(hash, time, hash, hash, hash, hash);
  const info = (fees: bigint) =>
    new TransactionsInfo(hash, hash, signature, fees, 3n, []);
  const makeBlock = (
    transaction?: FoliageTransactionBlock,
    details?: TransactionsInfo,
  ) =>
    new FullBlock(
      [],
      reward,
      null,
      proof,
      null,
      proof,
      null,
      foliage,
      transaction,
      details,
      null,
      [],
      null,
      0,
    );
  const empty = makeBlock();
  t.is(empty.foliageTransactionBlock, null);
  t.is(empty.transactionsInfo, null);
  const block = makeBlock(tx(123n), info(456n));
  const original = block.clone();
  block.foliageTransactionBlock = tx(789n);
  block.transactionsInfo = info(999n);
  t.is(block.foliageTransactionBlock!.timestamp, 789n);
  block.foliageTransactionBlock = null;
  t.is(block.foliageTransactionBlock, null);
  t.is(block.transactionsInfo!.fees, 999n);
  block.transactionsInfo = undefined;
  t.is(block.transactionsInfo, null);
  t.is(original.foliageTransactionBlock!.timestamp, 123n);
  t.is(original.transactionsInfo!.fees, 456n);
});

test("block record preserves an optional sub-epoch summary", (t) => {
  const record = (summary?: SubEpochSummary) =>
    new BlockRecord(
      hash,
      hash,
      1,
      1n,
      1n,
      0,
      output,
      null,
      hash,
      hash,
      1n,
      hash,
      hash,
      1n,
      0,
      false,
      0,
      42n,
      null,
      null,
      null,
      null,
      null,
      null,
      summary,
    );
  t.is(record().subEpochSummaryIncluded, null);
  const block = record(new SubEpochSummary(hash, hash, 2));
  const original = block.clone();
  block.subEpochSummaryIncluded = new SubEpochSummary(hash, hash, 3);
  t.is(block.subEpochSummaryIncluded!.numBlocksOverflow, 3);
  block.subEpochSummaryIncluded = null;
  t.is(block.subEpochSummaryIncluded, null);
  t.is(original.subEpochSummaryIncluded!.numBlocksOverflow, 2);
  t.is(block.timestamp, 42n);
});
