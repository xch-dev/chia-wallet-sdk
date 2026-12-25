import test from "ava";

import {
  Clvm,
  Coin,
  CoinSpend,
  fromHex,
  toHex,
  XchandlesConstants,
} from "../index.js";

// An XCHandles registry, and a spend whose new handle slot can't be represented
const REGISTRY =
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
    "3adb63e8b47c9fffa00202020202020202020202020202020202020202020202020202020202" +
    "020202a0eff07522495060c066f66f32acc2a77e3a3e737aca8baea4d1a64ea4cdc13da9ffff" +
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
    "04ffff04ffff0133ffff04ffff02ff0affff04ff0effff04ff05ffff04ffff02ff0affff04ff" +
    "0effff04ff17ffff04ffff0bffff0101ff1780ff8080808080ffff04ffff0bffff0101ff4f80" +
    "ffff04ffff02ff0cffff04ff0cff82019f8080ff80808080808080ffff04ffff0101ffff04ff" +
    "ff04ff0bff8080ff8080808080ffff02ff08ffff04ff08ff81df808080ffff04ffff04ffff04" +
    "ffff01ff02ffff03ff05ffff01ff04ff09ffff02ff02ffff04ff02ffff04ff0dff0780808080" +
    "ffff01ff02ffff03ff07ffff01fe860bdb55dfffffffff018080ff018080ff0180fffe83aaef" +
    "ff80ffff04ffff01ff0bffff0102ffff0bffff0182010280ffff0bffff0102ffff0bffff0102" +
    "ffff0bffff0182010180ff0580ffff0bffff0102fffe8402f6dbffffff0bffff010180808080" +
    "ffff01ff02ffff03ff03ffff01ff0bffff0102ffff0bffff0182010480fe823effffff01fe82" +
    "2dbd80ff01808080ff018080ffff04ffff01a0afa03f2903f9e4a293523237799074b13ab236" +
    "1f250df10de5df884b0b09a22bffff04ffff01fe8305bfffff01808080ffff04ffff01a09441" +
    "eabc1460720ca1acd75a51865479d6372111249a910b7c5b486dc77c9268ff018080ffff04ff" +
    "ff01a0743f25301bfcbf836d59bdbf541db621d8e7f0d213e2e7e5a7f26517ab7a2109ffff04" +
    "ffff01ffa0fb6212d3d7c20ee177180731ae2c9e059e819213848b5d23ecf1d4bbe19736edff" +
    "a08ee355d14c37a5f3c34b98a47e14c55b3be5aa12221aadf2f48bef522eb00665a0e4f394a8" +
    "6817e18f2b89c6fdbe656bcd5fb0e6475ecc91ab5496d64ea2e23c42ff0180808080ff018080" +
    "80";
const SOLUTION =
  "ffffa05a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5affa05b" +
    "5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5bff0180ff01ffff" +
    "ffff02ffff01ff02ffff01ff02ffff01ff02ffff03ffff22ffff22ffff22ffff22ffff22ffff" +
    "09ff82017fffff0bffff0101ff82bbff8080ffff20ff825bff8080ffff0aff82017fff8204ff" +
    "8080ffff0aff8206ffff82017f8080ffff09ff8202bfffff02ff09ffff04ff09ff8209ff8080" +
    "8080ffff09ff8205bfffff02ff09ffff04ff09ff8213ff80808080ffff01ff02ffff01ff02ff" +
    "ff01ff04ff8202ffffff04ffff04ffff0151ffff04ff82afffff808080ffff04ffff04ffff01" +
    "42ffff04ffff0112ffff04ff80ffff04ffff02ff57ffff04ff81f7ffff04ff82017fffff04ff" +
    "ff0bffff0101ffff02ff27ffff04ff27ffff04ff829fffffff04ffff04ff8213ffffff04ff83" +
    "015fffff821bff8080ff8301dfff8080808080ff8080808080ff8080808080ffff04ffff04ff" +
    "ff0142ffff04ffff0112ffff04ff80ffff04ffff02ff57ffff04ff81f7ffff04ff82017fffff" +
    "04ffff0bffff0101ffff02ff27ffff04ff27ffff04ff83013fffffff04ffff04ff821bffffff" +
    "04ff8213ffff8302bfff8080ff8303bfff8080808080ff8080808080ff8080808080ffff04ff" +
    "ff02ff81b7ffff04ffff04ff57ff81f780ffff04ff82017fffff02ff27ffff04ff27ffff04ff" +
    "80ffff04ffff04ff8205ffff820bff80ffff04ffff10ff82afffff1b80ff8302ffff80808080" +
    "80808080ffff04ffff02ff81b7ffff04fffe82056fffff04ff82017fffff02ff27ffff04ff27" +
    "ffff04ffff10ff829fffffff010180ffff04ffff04ff8213ffffff04ff83015fffff8205ff80" +
    "80ff8301dfff80808080808080ffff04ffff02ff81b7ffff04fffe82056fffff04ff82017fff" +
    "ff02ff27ffff04ff27ffff04ffff10ff83013fffffff010180ffff04ffff04ff821bffffff04" +
    "ff8205ffff8302bfff8080ff8303bfff80808080808080ffff04ffff04ffff0142ffff04ffff" +
    "0113ffff04ffff0101ffff04ff02ffff04ff13ff808080808080ffff04ffff04ffff013effff" +
    "04ffff0effff0172ff0280ff808080ffff04ffff04ffff0143ffff04ffff0112ffff04ffff0e" +
    "ffff0161ff0280ffff04ff09ff8080808080ffff03ffff09ff09ff0d80ff80ffff04ffff04ff" +
    "ff0143ffff04ffff0112ffff04ffff0effff0162ff0280ffff04ff0dff8080808080ff808080" +
    "80808080808080808080ffff04ffff02ff8213ffffff04ffff02ff2bffff04ff7bffff04ff5f" +
    "ffff04ff8302ffffffff04ffff0bffff0101ffff02ff13ffff04ff13ffff04ffff04ffff04ff" +
    "82057fff821bff80ffff04ff820b7fff8237ff8080ffff04ffff04ff830177ffff8303ffff80" +
    "ff83017fff8080808080ff808080808080ff821bff8080ff018080ffff04ffff04ffff02ff15" +
    "ffff04ff3dffff04ff0bffff04ffff02ff09ffff04ff09ffff04ff0bffff04ff83013fffff17" +
    "80808080ffff04ff829fffff808080808080ffff02ff15ffff04ff3dffff04ff0bffff04ffff" +
    "02ff09ffff04ff09ffff04ff0bffff04ff8301bfffff1780808080ffff04ff82dfffff808080" +
    "80808080ff018080ffff01ff088080ff0180ffff04ffff02ff8209ffff820dff80ff018080ff" +
    "ff04ffff04ffff01ff02ffff03ffff07ff0380ffff01ff0bffff0102ffff02ff02ffff04ff02" +
    "ff058080ffff02ff02ffff04ff02ff07808080ffff01ff0bffff0101ff038080ff0180ffff04" +
    "ffff01ff0bffff0102ffff0bffff0182010280ffff0bffff0102ffff0bffff0102ffff0bffff" +
    "0182010180ff0580ffff0bffff0102fffe835edbffffff0bffff010180808080ffff04ffff01" +
    "ff04ffff0133ffff04ffff02ff04ffff04ff06ffff04ff05ffff04ffff0bffff0101ff0780ff" +
    "8080808080ffff04ff80ffff04ffff04ff05ff8080ff8080808080ffff01ff02ffff03ff03ff" +
    "ff01ff0bffff0102ffff0bffff0182010480fe82fbffffff01fe822dbd80ff0180808080ff01" +
    "8080ffff04ffff01a07faa3253bfddd1e0decb0906b2dc6247bbc4cf608f58345d173adb63e8" +
    "b47c9fffff04ffff01a0eff07522495060c066f66f32acc2a77e3a3e737aca8baea4d1a64ea4" +
    "cdc13da9ffff04ffff01a0b270fcbb2a0b516830f991e9e7fa5c254098c2594aa3084bb14bd2" +
    "a75802ec5dffff04ffff01a0997a090fa25a2a7e454ab6c003a35b9dd277960e82ce43c78a7d" +
    "51f9c00adb00ff01808080808080ffffff02ff03ffa0d5747455a933e6b6e2ebe466119947ed" +
    "4da4ea536844046b4bec128312075743ffa00006107db9bd4c4f79f5205a50069d2528294c6e" +
    "fea31cbf79ec0292d5aead0dffa0ed3ee37ef50feaad4311f116059977d8b4a96bfbd4705fce" +
    "f8f20193afefffb68080ffffffa0395fced32ca1987666678d466cdf9b8a59daf590930631ea" +
    "b7b6fda7c8d0be0affffa0010101010101010101010101010101010101010101010101010101" +
    "0101010101a0fefefefefefefefefefefefefefefefefefefefefefefefefefefefefefefefe" +
    "ffffff02ffff01ff02ffff01ff0bffff0102fffe84175ae9ffffff0bffff0102fffe850b7ad7" +
    "4fffffff0bffff0102ffff02ff02ffff04ff02ffff04ffff0bffff0101ff0580ffff04ff0bff" +
    "ff04ff17ff808080808080fe860f77ad74ffff8080ffff04fffe840b6d74ffff018080ffff04" +
    "ffff01a037bef360ee858133b69d595a906dc45d01af50379dad515eb9518abb7c1d2a7affff" +
    "04ffff01a0ce041765675ad4d93378e20bd3a7d0d97ddcf3385fb6341581b21d4bc9e3e69eff" +
    "0180808001ffffff02ffff01ff02ffff01ff02ffff03ffff15ff7fff8080ffff01ff04ffff12" +
    "ff7fff05ffff13ffff02ffff03ffff15ffff0dff5f80ffff010280ffff01ff03ffff15fffe57" +
    "ffff010480ffff03ffff09fffe2bffff010580ffff0110ffff02ffff03ffff15fffe81afffff" +
    "013f80ffff01ff0880ffff01ff010280ff018080ffff03ffff09fffe57ffff010380ffff0182" +
    "0080ffff01408080fe853db69fffffff0180ffff03ffff02ff02ffff04ff02ff5f8080ffff01" +
    "02ffff0101808080ffff12ff7fff0b8080fe82f576ff0180ffff04ffff01ff02ffff03ff03ff" +
    "ff01ff02ffff01ff02ffff03ffff22ffff15ff04ffff016080ffff15ffff017bff048080ffff" +
    "01ff02ff05ffff04ff05ff068080ffff01ff02ffff03ffff22ffff15ff04ffff012f80ffff15" +
    "ffff013aff048080ffff01ff10fffe8201bfffff010180fe8401edffffff018080ff0180ffff" +
    "04ffff04ffff0cff03ff80fe837b6edfffff0cff03fe7b80ff018080ffff018080ff0180ff01" +
    "8080ffff04ffff018203e8ffff04ffff018401e28500ff01808080ff848ec04d00ff80ff8561" +
    "6c69636501ffff03ffa000000000000000000000000000000000000000000000000000000000" +
    "00000000ff05ffa01e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e" +
    "1e1ea01f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1fffff04" +
    "ffa0ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff06fe81" +
    "f7ffffa01515151515151515151515151515151515151515151515151515151515151515a016" +
    "16161616161616161616161616161616161616161616161616161616161616ffffa017171717" +
    "17171717171717171717171717171717171717171717171717171717a0181818181818181818" +
    "1818181818181818181818181818181818181818181818ffa019191919191919191919191919" +
    "19191919191919191919191919191919191919a0141414141414141414141414141414141414" +
    "1414141414141414141414141414808080";

test("the slots next to a registration are reported if it can't be represented", (t) => {
  const clvm = new Clvm();
  const puzzle = clvm.deserializeWithBackrefs(fromHex(REGISTRY));
  const spend = new CoinSpend(
    new Coin(Buffer.alloc(32, 5), puzzle.treeHash(), 1n),
    puzzle.serialize(),
    clvm.deserializeWithBackrefs(fromHex(SOLUTION)).serialize()
  );
  const constants = XchandlesConstants.new(
    Buffer.alloc(32, 2),
    Buffer.alloc(32, 3),
    4,
    Buffer.alloc(32, 4)
  );

  const registry = clvm.xchandlesRegistryFromSpend(spend, constants)!;
  const child = clvm.xchandlesRegistryFromParentSpend(spend, constants)!;
  t.is(toHex(child.puzzleHash()), toHex(registry.puzzleHash()));

  const [log] = registry.pendingLogs();
  t.is(log.kind, "Unparsed");
  t.is(log.register, null);
  t.is(log.unparsed!.actionPuzzleHash.length, 32);
  t.true(log.unparsed!.error.length > 0);

  // The counters of the slots on the left and right of the new one
  t.deepEqual(
    log.unparsed!.spentHandleSlots.map((slot) => slot.counter),
    [3n, 4n]
  );
  t.deepEqual(
    log.unparsed!.createdHandleSlots.map((slot) => slot.counter),
    [4n, 5n]
  );
  t.is(registry.pendingCreatedHandleSlots().length, 2);
});
