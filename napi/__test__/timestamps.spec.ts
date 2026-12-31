import test from "ava";

import { Simulator } from "../index.js";

test("simulator clocks distinguish peak from scheduled time", (t) => {
  const sim = Simulator.withTimestamps(100n, 5n);
  sim.passTime(10n);
  t.is(sim.timestamp(), 100n);
  t.is(sim.nextTimestamp(), 115n);
  sim.createBlock();
  t.is(sim.timestamp(), 115n);
  t.is(Simulator.withTimestamps(100n, 0n).nextTimestamp(), 100n);
  t.true(Simulator.withRealTime().timestamp() > 0n);
});
