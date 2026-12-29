import test from "ava";

import {
  FoliageBlockData,
  PoolTarget,
  SecretKey,
  Signature,
} from "../pkg/chia_wallet_sdk_wasm.js";

test("optional RPC signatures are borrowed and can be cleared", (t) => {
  const hash = new Uint8Array(32);
  const target = new PoolTarget(hash, 0);
  const signature = SecretKey.fromSeed(hash).sign(hash);
  const data = new FoliageBlockData(hash, target, signature, hash, hash);
  const copy = data.clone();
  t.deepEqual(data.poolSignature!.toBytes(), signature.toBytes());
  data.poolSignature = Signature.infinity();
  t.true(data.poolSignature!.isInfinity());
  data.poolSignature = undefined;
  t.is(data.poolSignature, undefined);
  t.deepEqual(copy.poolSignature!.toBytes(), signature.toBytes());

  const empty = new FoliageBlockData(hash, target, undefined, hash, hash);
  t.is(empty.poolSignature, undefined);
  empty.poolSignature = signature;
  t.deepEqual(empty.poolSignature!.toBytes(), signature.toBytes());
});
