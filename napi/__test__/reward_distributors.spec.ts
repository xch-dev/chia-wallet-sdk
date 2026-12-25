import test from "ava";

import {
  Clvm,
  Coin,
  CoinSpend,
  CommitmentSlot,
  EntrySlot,
  fromHex,
  LineageProof,
  RewardDistributorCommitmentSlotValue,
  RewardDistributorConstants,
  RewardDistributorEntrySlotValue,
  RewardDistributorRewardSlotValue,
  RewardDistributorType,
  RewardSlot,
  toHex,
} from "../index.js";

const LAUNCHER_ID = Buffer.alloc(32, 1);
const CLAWBACK = Buffer.alloc(32, 2);

function proof() {
  return new LineageProof(Buffer.alloc(32, 3), Buffer.alloc(32, 4), 1n);
}

test("the extra zeros of reward distributor amounts are part of the slot", (t) => {
  const clvm = new Clvm();
  // 100 with two extra zeros
  const amount = clvm.atom(Buffer.from([0, 0, 100]));

  const reward = new RewardDistributorRewardSlotValue(0n, 5000n, false, 100n);
  t.is(reward.rewardsLeadingZeros, 0);
  const rewardHash = RewardSlot.new(proof(), LAUNCHER_ID, reward).valueHash();
  reward.rewardsLeadingZeros = 2;
  const rewardSlot = RewardSlot.new(proof(), LAUNCHER_ID, reward);
  t.is(rewardSlot.value.rewards, 100n);
  t.is(rewardSlot.value.rewardsLeadingZeros, 2);
  t.not(toHex(rewardSlot.valueHash()), toHex(rewardHash));
  t.is(
    toHex(rewardSlot.valueHash()),
    toHex(
      clvm
        .pair(
          clvm.int(0n),
          clvm.pair(clvm.int(5000n), clvm.pair(clvm.nil(), amount)),
        )
        .treeHash(),
    ),
  );

  const commitment = new RewardDistributorCommitmentSlotValue(
    5000n,
    CLAWBACK,
    100n,
  );
  t.is(commitment.rewardsLeadingZeros, 0);
  commitment.rewardsLeadingZeros = 2;
  t.is(
    toHex(CommitmentSlot.new(proof(), LAUNCHER_ID, commitment).valueHash()),
    toHex(
      clvm
        .pair(clvm.int(5000n), clvm.pair(clvm.atom(CLAWBACK), amount))
        .treeHash(),
    ),
  );
});

// A distributor spend that unstakes 5 of the 7 shares of an entry whose counter is -1
const DISTRIBUTOR =
  "ff02ffff01ff02ffff01ff02ffff03ffff18ff2fff3480ffff01ff04ffff04ff20ffff04ff2f" +
  "ff808080ffff04ffff02ff3effff04ff02ffff04ff05ffff04ffff02ff2affff04ff02ffff04" +
  "ff27ffff04ffff02ffff03ff77ffff01ff02ff36ffff04ff02ffff04ff09ffff04ff57ffff04" +
  "ffff02ff2effff04ff02ffff04ff05ff80808080ff808080808080ffff011d80ff0180ffff04" +
  "ffff02ffff03ff77ffff0181b7ffff015780ff0180ff808080808080ffff04ff77ff80808080" +
  "8080ffff02ff3affff04ff02ffff04ff05ffff04ffff02ff0bff5f80ffff01ff808080808080" +
  "8080ffff01ff088080ff0180ffff04ffff01ffffffff4947ff0233ffff0401ff0102ffffff20" +
  "ff02ffff03ff05ffff01ff02ff32ffff04ff02ffff04ff0dffff04ffff0bff3cffff0bff34ff" +
  "2480ffff0bff3cffff0bff3cffff0bff34ff2c80ff0980ffff0bff3cff0bffff0bff34ff8080" +
  "808080ff8080808080ffff010b80ff0180ffff02ffff03ffff22ffff09ffff0dff0580ff2280" +
  "ffff09ffff0dff0b80ff2280ffff15ff17ffff0181ff8080ffff01ff0bff05ff0bff1780fe82" +
  "f6ffff0180ff02ffff03ff0bffff01ff02ffff03ffff02ff26ffff04ff02ffff04ff13ff8080" +
  "8080ffff01ff02ffff03ffff20ff1780ffff01ff02ffff03ffff09ff81b3ffff01818f80ffff" +
  "01ff02ff3affff04ff02ffff04ff05ffff04ff1bffff04ff34ff808080808080ffff01ff04ff" +
  "ff04ff23ffff04ffff02ff36ffff04ff02ffff04ff09ffff04ff53fe8b76ddab6d6daedbffff" +
  "ffff808080ff738080fffe378080ff0180fe8307afffff0180ffff01ff04ff13ffff02ff3aff" +
  "ff04ff02ffff04ff05ffff04ff1bffff04ff17ff8080808080808080ff0180ffff01ff02ffff" +
  "03ff17ff80fe82f5ffff018080ff0180ffffff02ffff03ffff09ff09ff3880ffff01ff02ffff" +
  "03ffff18ff2dffff010180ffff01ff0101ff8080ff0180ff8080ff0180ff0bff3cffff0bff34" +
  "ff2880ffff0bff3cffff0bff3cfffe855b75b76cffff0580ffff0bff3cffff02ff32ffff04ff" +
  "02ffff04ff07ffff04ffff0bff34ff3480ff8080808080fe8603ddd6ddb3ff8080ffff02ffff" +
  "03ffff07ff0580ffff01ff0bffff0102ffff02ff2effff04ff02ffff04ff09ff80808080ffff" +
  "02ff2effff04ff02ffff04ff0dff8080808080ffff01ff0bffff0101ff058080ff0180ff02ff" +
  "ff03ffff21ff17ffff09ff0bff158080ffff01ff04ff30ffff04ff0bff808080fe827abfff01" +
  "80ff018080ffff04ffff01ffa07faa3253bfddd1e0decb0906b2dc6247bbc4cf608f58345d17" +
  "3adb63e8b47c9fffa00a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a" +
  "0a0a0aa0eff07522495060c066f66f32acc2a77e3a3e737aca8baea4d1a64ea4cdc13da9ffff" +
  "04ffff01ff02ffff01ff02ffff01ff02ffff03ff5fffff01ff02ff05ffff04ffff04ff0bff17" +
  "80ffff04ffff02ff1effff04ff1effff04ffff04ffff02ff0cffff04ffff04ff04ffff04ff0a" +
  "ff168080ffff04ffff04ff80ff5f80ffff04ff0bff2f80808080ff2f80ffff04ff80ffff04ff" +
  "ff04ffff04ff80ff1780ff8080ff81bf8080808080ff81ff808080fe837b6fffff0180ffff04" +
  "ffff04ffff04ffff01ff02ffff03ffff07ff0380ffff01ff0bffff0102ffff02ff02ffff04ff" +
  "02ff058080ffff02ff02ffff04ff02ff07808080ffff01ff0bffff0101ff038080ff0180ffff" +
  "01ff02ffff03ff0dffff01ff02ffff03ffff02ffff03ff35ffff01ff09ff0bffff02ff0affff" +
  "04ff0affff04ff35ffff0bffff0101ffff02ff08ffff04ff08ffff02ff25ff0f808080808080" +
  "8080ffff01ff02ff0effff04ff0effff04ff25ff0980808080ff0180ffff01ff02ff0cffff04" +
  "ff02ffff04ffff04fffe832ddd7fff1d80ff07808080fe831edfffff0180ffff010980ff0180" +
  "80ffff04ffff01ff02ffff03ff0dffff01ff02ff02ffff04ff02ffff04ffff04ffff17ff09ff" +
  "ff0181ff80ff1d80ffff0bffff0102ffff03ffff18ff09ffff010180ff15ff0780ffff03fffe" +
  "15ff07ff158080808080ffff010780ff0180ffff04ffff01ff02ffff03ffff09ff0bff0580ff" +
  "ff01ff0101ffff01ff02ff02ffff04ff02ffff04ff05ff0f80808080ff0180ffff01ff02ffff" +
  "03ff09ffff01ff02ff02ffff04ff02ffff04ffff04ff19ff0d80ffff04ffff04ff37ff0b80ff" +
  "ff04ffff02ffff02ff11ff0d80ffff04ff27ff2f8080ff3f8080808080ffff01ff04ff27fffe" +
  "83015b778080ff0180808080ff018080ffff04ffff01ff02ffff01ff02ffff01ff02ffff01ff" +
  "02ffff01ff04ffff04ffff0133ffff04ffff02ff2dffff04ff3dffff04ff0bffff04ffff02ff" +
  "2dffff04ff3dffff04ff82017fffff04ffff0bffff0101ff82017f80ff8080808080ffff04ff" +
  "ff0bffff0101ff8204ff80ffff04ffff02ff15ffff04ff15ff8219ff8080ff80808080808080" +
  "ffff04ffff0101ffff04ffff04ff81bfff8080ff8080808080ffff04ffff04ffff0142ffff04" +
  "ffff0117ffff04ffff02ff15ffff04ff15ffff04ffff0101ffff04ffff04ffff0133ffff04ff" +
  "2fffff04ffff02ff5fff8219ff80ffff04ffff04ff2fff8080ff8080808080ff0680808080ff" +
  "ff04ffff30ff8207ffff17ffff02ff5fff8206ff8080ff8080808080ff048080ffff04ffff02" +
  "ff04ffff04ff04ffff04ff80ffff04ff80ff8206ff80808080ff018080ffff04ffff04ffff01" +
  "ff02ffff03ff17ffff01ff02ffff03ffff09ff47ffff0181d680ffff01ff02ff02ffff04ff02" +
  "ffff04ff05ffff04ffff04ff67ff0b80ffff04ff37ff1f8080808080ffff01ff02ff02ffff04" +
  "ff02ffff04ffff04ff27ff0580ffff04ff0bfe8376ddff80808080ff0180ffff01ff02ffff03" +
  "ff1fffff01ff02ff02ffff04ff02ffff04ff05ffff04ff0bff1f80808080ffff01ff04ff05ff" +
  "0b8080ff018080ff0180ffff04fffe83aaefffffff04ffff01ff0bffff0102ffff0bffff0182" +
  "010280ffff0bffff0102ffff0bffff0102ffff0bffff0182010180ff0580ffff0bffff0102ff" +
  "fe835edbffffff0bffff010180808080ffff01ff02ffff03ff03ffff01ff0bffff0102ffff0b" +
  "ffff0182010480fe823effffff01fe822dbd80ff0180808080ff018080ffff04ffff01a0afa0" +
  "3f2903f9e4a293523237799074b13ab2361f250df10de5df884b0b09a22bffff04ffff01a0b1" +
  "543c8e74d8738c68e5a905e50c850a451d02f54f1fbd353854ed521492923bffff04ffff01a0" +
  "8e56722a3a124835b3bddd8b666047678b0a312dc867129a3e16a7011bb5b6f3ffff04ffff01" +
  "02ffff04ffff01fe84016fffffff01808080808080ffff04ffff01a0610b4e6a89643e4d9689" +
  "d3a79ab7a204b83c0a3880bc03ecf3a8ea3da1761291ff018080ffff04ffff01a0c5059dba79" +
  "78ffdef5a721499411c2e34fff8ede53d1f97d712d3b96e2ba3829ffff04ffff01ff822710ff" +
  "0affff64821388ff821392821770ff0180808080ff01808080";
const SOLUTION =
  "ffffa05a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5affa05b" +
  "5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5bff0180ff01ffff" +
  "ffff02ffff01ff02ffff01ff02ffff01ff02ffff03ffff22ffff22ffff22ffff09ffff12ff04" +
  "ffff11ff8213bfff820b7f8080ffff10ffff12ff8204ffff2f80ff8206ff8080ffff15ff8206" +
  "ffffff0181ff8080ffff15ff2ffe82076b80ffff20ffff15ff04ff820f7f808080ffff01ff04" +
  "ffff04ff82013fffff04ffff11ff8202bfff8204ff80ffff04ffff11ff8205bfff0480ffff04" +
  "ffff04ff8213bfffff10ff821bbffe833b5fff80ff820fbf80808080ffff04ffff04ffff0155" +
  "ffff04ffff10ff8217bfff1780ff808080ffff04ffff04ffff0142ffff04ffff0112ffff04ff" +
  "80ffff04ffff02ff15ffff04ff1dffff04ff0bffff04ffff0bffff0101ffff02ff09ffff04ff" +
  "09ff82017f808080ff8080808080ff8080808080ffff04ffff04ffff0181d6ffff04ffff0133" +
  "ffff04ff82057fffff04ff8204ffffff04ffff04ff82057fff8080ff808080808080ffff04ff" +
  "ff04ffff0133ffff04ffff02ff15ffff04ff1dffff04ff0bffff04ffff0bffff0101ffff02ff" +
  "09ffff04ff09ffff04ffff10ff82027fffff010180ffff04ff82057fffff04ff820b7fffff11" +
  "ff820f7fff0480808080808080ff8080808080ffff04ff80fe830edb7f8080ff068080808080" +
  "ffff01ff088080ff0180ffff04ffff02ff2fffff04ff819fffff04ff8202bfff8201ff808080" +
  "ff018080ffff04ffff04ffff01ff02ffff03ffff07ff0380ffff01ff0bffff0102ffff02ff02" +
  "ffff04ff02ff058080ffff02ff02ffff04ff02ff07808080ffff01ff0bffff0101ff038080ff" +
  "0180ffff04ffff01ff0bffff0102ffff0bffff0182010280ffff0bffff0102ffff0bffff0102" +
  "ffff0bffff0182010180ff0580ffff0bffff0102fffe835edbffffff0bffff010180808080ff" +
  "ff01ff02ffff03ff03ffff01ff0bffff0102ffff0bffff0182010480fe823effffff01fe822d" +
  "bd80ff01808080ff018080ffff04ffff01a065dabf50367099a41de153feca4f46eb3f3ff18e" +
  "185dcdae13a63825e04c1e9affff04ffff01830186a0ffff04ffff0101ffff04ffff01ff02ff" +
  "ff01ff02ffff01ff02ffff03ffff22ffff20ff2f80ffff15ff8202ffff808080ffff01ff04ff" +
  "8202ffffff04ffff04ffff0142ffff04ffff0117ffff04ffff02ff04ffff04ff04ffff04ffff" +
  "0101ffff04ffff04ffff0133ffff04ff5fffff04ff82017fffff04ffff04ff5fff8080ff8080" +
  "808080ffff01ffff52ff80808080808080ffff04ffff30ff81bfffff02ff05ffff04ff17ff82" +
  "03ff8080ff82017f80ff8080808080ffff04ffff04ffff0143ffff04ffff0112ffff04ffff0e" +
  "ffff0175ff81bf80fffe8556dadb5b7f808080ffff04ffff04ffff0142ffff04ffff0112ffff" +
  "04ff80ffff04ffff0bffff0102fffe870175aeffffffffffff0bffff0102ffff0bffff0102ff" +
  "ff0bffff0182010180ff0b80ffff0bffff0102ffff02ff06ffff04ff06ffff04ffff0bffff01" +
  "01ffff02ff04ffff04ff04ffff04ff5fffff04ff8202ffff82017f8080808080ff80808080ff" +
  "ff0bffff010180808080ff8080808080ff8080808080fe843db6ffffff0180ffff04ffff04ff" +
  "fe83abbffffe840ed77fffff018080ffff04ffff01ff02ffff01ff02ffff01ff0bffff0102ff" +
  "fe8505d6bbffffffff0bffff0102fffe850b7b6d77ffffff0bffff0102ffff02ff02ffff04ff" +
  "02ffff04ffff0bffff0101ff0580ffff04ff0bffff04ff17ff808080808080fe860f77b6d77f" +
  "ff8080ffff04fffe8302d77fff018080ffff04ffff01a037bef360ee858133b69d595a906dc4" +
  "5d01af50379dad515eb9518abb7c1d2a7affff04ffff01a08aa0e40c78aa01abbb735f53626d" +
  "16400008877dfba0b3d9a4610a6bca13f310ff01808080ffff04ffff01a0967d35d02fea108b" +
  "36be7cf6ea7cba304842f4b7892f0b25f99a87145214c00affff04ffff01a0e3bcb298e5f5fd" +
  "7f32fc0181619fed788e0abedf93025cb3e02c3d58460b3d32ff0180808080ff018080808080" +
  "80ffffff02ff07ffa0188d17ea0833067d5702a0d66b751cebcce61b945ba8c186819e39c68c" +
  "d5ad71ffa01a67a981a9f16f58f9c6c3e2279fd3671c2b9d61e1cf5d1521109451a3834195ff" +
  "a00778697bd2bcf9f47a961a5b5fbac510892823ec6ff333d9427db828581d5d878080ffffff" +
  "ff81ffffa01010101010101010101010101010101010101010101010101010101010101010ff" +
  "5a07ffff3280ffa0141414141414141414141414141414141414141414141414141414141414" +
  "1414ff05ff058080a00c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c" +
  "0c0c0c80";

// The same distributor pays out an entry, which makes its reserves negative until the next action
const UNPARSED_SOLUTION =
  "ffffa05a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5affa05b" +
  "5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5bff0180ff01ffff" +
  "ffff02ffff01ff02ffff01ff02ffff03ffff22ffff22ffff22ffff09ffff12ffff11ff8204ef" +
  "ff8207ff80ff8205ff80ffff10ffff12ff81bfff1780ff8202ff8080ffff15ff8202ffffff01" +
  "81ff8080ffff15ff17fe82076b80ffff20ffff15ff0bff81bf808080ffff01ff04ffff04ff4f" +
  "ffff04ffff11ff81affe82eb7fffff04ff82016fffff04ffff04ff8204efffff10ff8206effe" +
  "833b5fff80ff8203ef80808080ffff04ffff04ffff0142ffff04ffff0112ffff04ff80ffff04" +
  "ffff02ff04ffff04ff0affff04ff05ffff04ffff0bffff0101ffff02ff0effff04ffff04ff5f" +
  "ff82017f80ffff04ff8207ffff8205ff80808080ff8080808080ff8080808080ffff04ffff04" +
  "ffff0133ffff04ffff02ff04ffff04ff0affff04ff05ffff04ffff0bffff0101ffff02ff0eff" +
  "ff04ffff04ffff10ff5fffff010180ff82017f80ffff04ff8204efff8205ff80808080ff8080" +
  "808080ffff04ff80ffff04ffff04ff82017fff8080ff8080808080ffff04ffff04ffff013eff" +
  "ff04ffff0effff0170ffff0bffff0102ffff0bffff0101ff82017f80ffff0bffff0101ff81bf" +
  "808080ff808080ffff04ffff04ffff0181d6ffff04ffff0133ffff04ff82017fffff04ff81bf" +
  "fe831db7ff808080ff808080808080ffff01ff088080ff0180ffff04ffff04ffff01ff0bffff" +
  "0102ffff0bffff0182010280ffff0bffff0102ffff0bffff0102ffff0bffff0182010180ff05" +
  "80ffff0bffff0102ffff02ff02ffff04ff02ff078080ffff0bffff010180808080ffff04ffff" +
  "01ff02ffff03ff03ffff01ff0bffff0102ffff0bffff0182010480fe827dffffff01fe822dbd" +
  "80ff0180ffff01ff0bffff0102ffff0bffff0101ff0480ffff0bffff0102ffff0bffff0101ff" +
  "0680ffff0bffff0102ffff0bffff0101ff0580ffff0bffff0101ff07808080808080ff018080" +
  "ffff04ffff01a065dabf50367099a41de153feca4f46eb3f3ff18e185dcdae13a63825e04c1e" +
  "9affff04ffff0101ffff04ffff0101ff0180808080ffff02ffff01ff02ffff03ffff22ffff22" +
  "ffff15ff8203f7ff8202f780ffff15ff2fff808080ffff09ff3fffff13ffff12ff2fff0580ff" +
  "ff01822710808080ffff01ff04ffff04ff27ffff04ffff11ffff10ff57ff2f80ff3f80ffff04" +
  "ff81b7ffff04ffff04ff820277ffff10ff820377ffff12ffff11ff2fff3f80ff0b808080ff82" +
  "01f780808080ffff04ffff04ffff013effff04ffff0effff0169ffff0bffff0102ffff0bffff" +
  "0101ff2f80ffff0bffff0101fe833abfff8080ff808080ffff04ffff04ffff0181d6ffff04ff" +
  "ff0133ffff04ff02ffff04ff3fffff04ffff04ff02ff8080ff808080808080ff80808080fe83" +
  "07b6bfff0180ffff04ffff01a00b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b" +
  "0b0b0b0b0b0b0bffff04ffff0180fe82edbf808080ffffff05ff80ffa0a61e45d2efa13e86a8" +
  "7c95bd7cddb44c753736628510c7c5c6036b5ddf0afcf2ffa0b36323374bc01f066c619c1d2b" +
  "22e7f653c17b312f19a022f4fbb0cab6fff383ffa044db74c3ad1248ab33a45fb105509418f5" +
  "270482da43fedf701819235449d3f680ffff02ff02ffa04a7d865c7cf9e94d70092d52ffc2a6" +
  "6e4763207ce0bf1c1dd7ea008de251980affa00374b9f9fab7e5522705f8cbd6ce041749902d" +
  "7ccc60152824731cbc1522372efe8203ef80ffffff81ffff824e20ffa0101010101010101010" +
  "1010101010101010101010101010101010101010101010ff80ff8207d05affff824e208080a0" +
  "0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c80";

function parseDistributor(clvm: Clvm, solution: string) {
  const puzzle = clvm.deserializeWithBackrefs(fromHex(DISTRIBUTOR));
  const spend = new CoinSpend(
    new Coin(Buffer.alloc(32, 5), puzzle.treeHash(), 1n),
    puzzle.serialize(),
    clvm.deserializeWithBackrefs(fromHex(solution)).serialize(),
  );
  const constants = RewardDistributorConstants.withoutLauncherId(
    RewardDistributorType.cat(Buffer.alloc(32, 15)),
    Buffer.alloc(32, 11),
    1000n,
    1n,
    100_000n,
    1n,
    false,
    0n,
    10_000n,
    Buffer.alloc(32, 13),
  ).withLauncherId(Buffer.alloc(32, 10));

  return clvm.rewardDistributorFromSpend(spend, null, constants)!;
}

test("an entry with a negative counter is reported", (t) => {
  const distributor = parseDistributor(new Clvm(), SOLUTION);
  const [log] = distributor.pendingLogs();
  t.is(log.kind, "Unstake");
  t.is(log.unparsed, null);

  const { spentEntrySlot, createdEntrySlot, spentDepositSlots } = log.unstake!;
  t.is(spentEntrySlot.counter, -1n);
  t.is(spentEntrySlot.shares, 7n);
  t.is(createdEntrySlot.counter, 0n);
  t.is(createdEntrySlot.shares, 2n);
  t.is(toHex(createdEntrySlot.payoutPuzzleHash), "10".repeat(32));
  t.is(spentDepositSlots.length, 1);
  t.is(spentDepositSlots[0].shares, 5n);
  t.is(distributor.pendingCreatedEntrySlots()[0].value.counter, 0n);
});

test("actions are reported if the state between them can't be represented", (t) => {
  const distributor = parseDistributor(new Clvm(), UNPARSED_SOLUTION);
  const logs = distributor.pendingLogs();
  t.deepEqual(
    logs.map((log) => log.kind),
    ["Unparsed", "Unparsed"],
  );

  const [payout, incentives] = logs.map((log) => log.unparsed!);
  t.true(payout.error.length > 0);
  t.is(payout.changes, null);
  t.is(payout.spentEntrySlots[0].counter, -1n);
  t.is(payout.createdEntrySlots[0].counter, 0n);
  t.is(payout.createdEntrySlots[0].shares, 2000n);
  t.is(incentives.createdEntrySlots.length, 0);
});

test("the counter of an entry slot can have any size", (t) => {
  const clvm = new Clvm();
  const payout = Buffer.alloc(32, 2);

  for (const counter of [
    0n,
    -1n,
    -129n,
    2n ** 64n - 1n,
    2n ** 64n,
    -(2n ** 200n),
  ]) {
    const value = new RewardDistributorEntrySlotValue(counter, payout, 5n, 7n);
    t.is(value.counter, counter);

    const slot = EntrySlot.new(proof(), LAUNCHER_ID, value);
    t.is(slot.value.counter, counter);
    t.is(
      toHex(slot.valueHash()),
      toHex(
        clvm
          .pair(
            clvm.int(counter),
            clvm.pair(clvm.atom(payout), clvm.pair(clvm.int(5n), clvm.int(7n))),
          )
          .treeHash(),
      ),
    );
  }
});
