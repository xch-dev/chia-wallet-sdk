import test from "ava";

import {
  Clvm,
  CoinSpend,
  FullNodeSimulator,
  Signature,
  Simulator,
  SpendBundle,
} from "../index.js";

test("both simulators enforce mempool conditions by default", (t) => {
  const clvm = new Clvm();
  const puzzle = clvm.parse("1");
  const solution = clvm.parse("((200))").serialize();
  for (const sim of [new Simulator(), new FullNodeSimulator()]) {
    const coin = sim.newCoin(puzzle.treeHash(), 1n);
    const bundle = new SpendBundle(
      [new CoinSpend(coin, puzzle.serialize(), solution)],
      Signature.infinity(),
    );
    if (sim instanceof Simulator) {
      t.throws(() => sim.newTransaction(bundle));
      sim.setMempoolMode(false);
      t.notThrows(() => sim.newTransaction(bundle));
    } else {
      t.false(sim.pushTx(bundle).success);
      sim.setMempoolMode(false);
      t.true(sim.pushTx(bundle).success);
    }
  }
});
