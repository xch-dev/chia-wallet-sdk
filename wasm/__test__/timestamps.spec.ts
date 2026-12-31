import test from "ava";

import { Simulator } from "../pkg/chia_wallet_sdk_wasm.js";

test("the real-time simulator keeps a manually scheduled future peak", (t) => {
  const sim = Simulator.withRealTime();
  const future = BigInt(Math.floor(Date.now() / 1000)) + 3600n;
  sim.setNextTimestamp(future);
  sim.createBlock();
  t.is(sim.timestamp(), future);
  t.true(sim.nextTimestamp() >= future);
});
