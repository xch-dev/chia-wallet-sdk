import test from "ava";

import {
  BlsPair,
  bytesEqual,
  Clvm,
  Coin,
  ConsensusConstants,
  Constants,
  curryTreeHash,
  fromHex,
  HandleNftMetadata,
  NftMetadata,
  NftMint,
  P2ParentCoin,
  PublicKey,
  SecretKey,
  Signature,
  Simulator,
  SpendBundle,
  spendBundleCost,
  toHex,
  treeHashAtom,
  treeHashPair,
} from "../index.js";

test("calculate coin id", (t) => {
  const coinId = new Coin(
    fromHex("4bf5122f344554c53bde2ebb8cd2b7e3d1600ad631c385a5d7cce23c7785459a"),
    fromHex("dbc1b4c900ffe48d575b5da5c638040125f65db0fe3e24494b76ea986457d986"),
    100n,
  ).coinId();

  t.true(
    bytesEqual(
      coinId,
      fromHex(
        "fd3e669c27be9d634fe79f1f7d7d8aaacc3597b855cffea1d708f4642f1d542a",
      ),
    ),
  );
});

test("byte equality", (t) => {
  const a = Uint8Array.from([1, 2, 3]);
  const b = Uint8Array.from([1, 2, 3]);

  t.true(bytesEqual(a, b));
  t.true(Buffer.from(a).equals(b));
});

test("byte inequality", (t) => {
  const a = Uint8Array.from([1, 2, 3]);
  const b = Uint8Array.from([1, 2, 4]);

  t.true(!bytesEqual(a, b));
  t.true(!Buffer.from(a).equals(b));
});

test("atom roundtrip", (t) => {
  const clvm = new Clvm();

  const expected = Uint8Array.from([1, 2, 3]);
  const atom = clvm.alloc(expected);

  t.true(bytesEqual(atom.toAtom()!, expected));
});

test("string roundtrip", (t) => {
  const clvm = new Clvm();

  const expected = "hello world";
  const atom = clvm.alloc(expected);
  t.is(atom.toString(), expected);
});

test("number roundtrip", (t) => {
  const clvm = new Clvm();

  for (const expected of [
    Number.MIN_SAFE_INTEGER,
    -1000,
    0,
    34,
    1000,
    Number.MAX_SAFE_INTEGER,
  ]) {
    const num = clvm.alloc(expected);
    t.is(num.toBoundCheckedNumber(), expected);
    t.is(num.toInt(), BigInt(expected));
  }
});

test("invalid number", (t) => {
  const clvm = new Clvm();

  for (const expected of [
    Number.MIN_SAFE_INTEGER - 1,
    Number.MAX_SAFE_INTEGER + 1,
    Infinity,
    -Infinity,
    NaN,
  ]) {
    t.throws(() => clvm.alloc(expected));
  }
});

test("bigint roundtrip", (t) => {
  const clvm = new Clvm();

  for (const expected of [
    0n,
    1n,
    420n,
    67108863n,
    -1n,
    -100n,
    -421489719874198729487129847n,
    4384723984791283749823764732649187498237483927482n,
  ]) {
    const num = clvm.alloc(expected);
    t.is(num.toInt(), expected);
  }
});

test("pair roundtrip", (t) => {
  const clvm = new Clvm();

  const ptr = clvm.pair(clvm.boundCheckedNumber(1), clvm.int(100n));
  const { first, rest } = ptr.toPair()!;

  t.is(first.toBoundCheckedNumber(), 1);
  t.is(rest.toInt(), 100n);
});

test("list roundtrip", (t) => {
  const clvm = new Clvm();

  const items = Array.from({ length: 10 }, (_, i) => i);
  const ptr = clvm.alloc(items);
  const list = ptr.toList()?.map((ptr) => ptr.toBoundCheckedNumber());

  t.deepEqual(list, items);
});

test("clvm value allocation", (t) => {
  const clvm = new Clvm();

  const shared = clvm.alloc(42);

  const manual = clvm.alloc([
    clvm.alloc(42),
    clvm.alloc("Hello, world!"),
    clvm.alloc(true),
    clvm.alloc(Uint8Array.from([1, 2, 3])),
    clvm.alloc([clvm.alloc(34)]),
    clvm.alloc(100n),
    shared,
  ]);

  const auto = clvm.alloc([
    42,
    "Hello, world!",
    true,
    Uint8Array.from([1, 2, 3]),
    [34],
    100n,
    shared,
  ]);

  t.true(bytesEqual(manual.treeHash(), auto.treeHash()));
});

test("public key roundtrip", (t) => {
  const clvm = new Clvm();

  const ptr = clvm.alloc(PublicKey.infinity());
  const pk = PublicKey.fromBytes(ptr.toAtom()!);

  t.true(bytesEqual(PublicKey.infinity().toBytes(), pk.toBytes()));
});

test("secret key from short seed throws", (t) => {
  t.throws(() => SecretKey.fromSeed(new Uint8Array(31)), {
    message: /expected at least 32 bytes, found 31/,
  });
  t.notThrows(() => SecretKey.fromSeed(new Uint8Array(32)));
});

test("many key pairs from an overflowing seed range throws", (t) => {
  const max = 2n ** 64n - 1n;
  t.throws(() => BlsPair.manyFromSeed(max, 2), { message: /overflows u64/ });
  t.is(BlsPair.manyFromSeed(max, 1).length, 1);
});

test("offer security coin from an offer without xch throws", (t) => {
  const clvm = new Clvm();
  const offer = new SpendBundle([], Signature.infinity());

  t.throws(() => clvm.createOfferSecurityCoin(offer), {
    message: /offer doesn't offer any XCH/,
  });
  t.throws(
    () =>
      clvm.createOfferSecurityCoinWithKey(
        offer,
        SecretKey.fromSeed(new Uint8Array(32)),
      ),
    { message: /offer doesn't offer any XCH/ },
  );
});

test("curry add function", (t) => {
  const clvm = new Clvm();

  const addMod = clvm.deserialize(fromHex("ff10ff02ff0580"));
  const addToTen = addMod.curry([clvm.alloc(10)]);
  const result = addToTen.run(
    clvm.alloc([5]),
    10000000n,
    true,
    ConsensusConstants.mainnet(),
  );

  t.is(result.value.toBoundCheckedNumber(), 15);
  t.is(result.cost, 1082n);
});

test("run with consensus rules", (t) => {
  const clvm = new Clvm();

  // (a (i (= (keccak256 (q . "foobar")) (q . hash)) (q . 1) (q x)) ()) uses keccak256 outside
  // of the softfork guard. It returns nil if the hash matches and raises otherwise.
  const program = clvm.deserialize(
    fromHex(
      "ff02ffff03ffff09ffff3effff0186666f6f62617280ffff01a038d18acb67d25c8bb9942764b62f18e17054f66a817bd4295423adf9ed98873e80ffff0101ffff01ff088080ff8080",
    ),
  );
  const mainnet = ConsensusConstants.mainnet();
  const hardFork2 = mainnet.hardFork2Height();

  // Before hard fork 2, keccak256 is only available inside the softfork guard.
  t.throws(() => program.run(clvm.nil(), 0n, false, mainnet));
  t.throws(() => program.run(clvm.nil(), 0n, false, mainnet, hardFork2 - 1));

  // From hard fork 2, it's available outside the guard too, even in mempool mode.
  const atFork = program.run(clvm.nil(), 0n, true, mainnet, hardFork2);
  t.true(atFork.value.isNull());

  // With no height, a network that activates hard fork 2 at genesis uses its rules.
  const genesisFork = mainnet.withHardFork2Height(0);
  const result = program.run(clvm.nil(), 0n, true, genesisFork);
  t.true(result.value.isNull());

  // (0x7f00 (q . 1)) uses an unknown operator, which returns nil outside of mempool mode, and
  // fails in mempool mode.
  const unknown = clvm.deserialize(fromHex("ff827f00ffff010180"));
  const lenient = unknown.run(clvm.nil(), 0n, false, mainnet, hardFork2);
  t.true(lenient.value.isNull());
  t.throws(() => unknown.run(clvm.nil(), 0n, true, mainnet, hardFork2));

  // modpow is disabled before hard fork 2.
  const modpow = clvm.deserialize(
    fromHex("ff3cffff0102ffff010affff018203e880"),
  );
  t.throws(() => modpow.run(clvm.nil(), 0n, false, mainnet));
  t.is(
    modpow
      .run(clvm.nil(), 0n, false, mainnet, hardFork2)
      .value.toBoundCheckedNumber(),
    24,
  );
});

test("curry roundtrip", (t) => {
  const clvm = new Clvm();

  const items = Array.from({ length: 10 }, (_, i) => i);
  const ptr = clvm.nil().curry(items.map((i) => clvm.alloc(i)));
  const uncurry = ptr.uncurry()!;
  const args = uncurry.args?.map((ptr) => ptr.toBoundCheckedNumber());

  t.true(bytesEqual(clvm.nil().treeHash(), uncurry.program.treeHash()));
  t.deepEqual(args, items);
});

test("clvm serialization", (t) => {
  const clvm = new Clvm();

  for (const [ptr, hex] of [
    [clvm.alloc(Uint8Array.from([1, 2, 3])), "83010203"],
    [clvm.alloc(420), "8201a4"],
    [clvm.alloc(100n), "64"],
    [
      clvm.pair(clvm.atom(Uint8Array.from([1, 2, 3])), clvm.int(100n)),
      "ff8301020364",
    ],
  ] as const) {
    const serialized = ptr.serialize();
    const deserialized = clvm.deserialize(serialized);

    t.true(bytesEqual(ptr.treeHash(), deserialized.treeHash()));
    t.is(hex as string, toHex(serialized));
  }
});

test("curry tree hash", (t) => {
  const clvm = new Clvm();

  const items = Array.from({ length: 10 }, (_, i) => i);
  const ptr = clvm.nil().curry(items.map((i) => clvm.alloc(i)));

  const treeHash = curryTreeHash(
    clvm.nil().treeHash(),
    items.map((i) => clvm.alloc(i).treeHash()),
  );
  const expected = ptr.treeHash();

  t.true(bytesEqual(treeHash, expected));
});

test("mint and spend nft", (t) => {
  const clvm = new Clvm();
  const simulator = new Simulator();
  const alice = simulator.bls(1n);

  const metadata = new NftMetadata(
    1n,
    1n,
    ["https://example.com"],
    null,
    ["https://example.com"],
    null,
    ["https://example.com"],
    null,
  );

  const result = clvm.mintNfts(alice.coin.coinId(), [
    new NftMint(
      clvm.nftMetadata(metadata),
      Constants.nftMetadataUpdaterDefaultHash(),
      alice.puzzleHash,
      alice.puzzleHash,
      300,
    ),
  ]);

  const spend = clvm.standardSpend(
    alice.pk,
    clvm.delegatedSpend(result.parentConditions),
  );

  clvm.spendCoin(alice.coin, spend);

  simulator.spendCoins(clvm.coinSpends(), [alice.sk]);

  const innerSpend = clvm.standardSpend(
    alice.pk,
    clvm.delegatedSpend([
      clvm.createCoin(alice.puzzleHash, 1n, clvm.alloc([alice.puzzleHash])),
    ]),
  );

  clvm.spendNft(result.nfts[0], innerSpend);

  const coinSpends = clvm.coinSpends();

  simulator.spendCoins(coinSpends, [alice.sk]);

  t.true(
    bytesEqual(
      clvm
        .nftMetadata(result.nfts[0].info.metadata.parseNftMetadata()!)
        .serialize(),
      result.nfts[0].info.metadata.serialize(),
    ),
  );

  t.is(
    spendBundleCost(coinSpends, ConsensusConstants.mainnet(), 9_500_000),
    61_437_425n,
  );
  t.is(spendBundleCost(coinSpends, ConsensusConstants.mainnet()), 66_418_338n);

  // The cost follows the network's fork heights: with the 3.0 hard fork before the given
  // height, it's the cost after the fork.
  t.is(
    spendBundleCost(
      coinSpends,
      ConsensusConstants.mainnet().withHardFork2Height(9_000_000),
      9_500_000,
    ),
    66_418_338n,
  );
});

test("create and parse condition", (t) => {
  const clvm = new Clvm();

  const puzzleHash = fromHex("ff".repeat(32));

  const condition = clvm.createCoin(puzzleHash, 1n, clvm.alloc([puzzleHash]));
  const parsed = condition.parseCreateCoin();

  t.true(parsed !== null && bytesEqual(parsed.puzzleHash, puzzleHash));
  t.true(parsed !== null && parsed.amount === 1n);

  t.deepEqual(
    parsed?.memos
      ?.toList()
      ?.map((memo) => memo.toAtom())
      .filter((memo) => memo !== null),
    [puzzleHash],
  );
});

test("parse melt condition with and without a puzzle hash", (t) => {
  const clvm = new Clvm();

  const puzzleHash = fromHex("ff".repeat(32));

  t.is(clvm.meltSingleton().parseMeltSingleton()?.puzzleHash, null);
  t.true(
    bytesEqual(
      clvm.meltSingleton(puzzleHash).parseMeltSingleton()!.puzzleHash!,
      puzzleHash,
    ),
  );
});

test("non-canonical opcode is not parsed as a condition", (t) => {
  const clvm = new Clvm();

  // (0x0033 0x01..01 1) isn't a CREATE_COIN to consensus, which only accepts the opcode 51.
  const condition = clvm.deserialize(
    fromHex(`ff820033ffa0${"01".repeat(32)}ff0180`),
  );

  t.is(condition.parseCreateCoin(), null);
});

test("messages are parsed whatever their list of arguments ends in", (t) => {
  const clvm = new Clvm();

  const sender = "01".repeat(32);

  // Consensus only reads the arguments that the mode asks for, so (67 23 0x02 sender . 1) is a valid message.
  for (const ending of ["", " . 1", " 1", " 1 . 1"]) {
    const args = `23 0x02 0x${sender}${ending}`;

    for (const parsed of [
      clvm.parse(`(66 ${args})`).parseSendMessage(),
      clvm.parse(`(67 ${args})`).parseReceiveMessage(),
    ]) {
      t.is(parsed?.mode, 23);
      t.is(toHex(parsed!.message), "02");
      t.is(toHex(parsed!.data[0].toAtom()!), sender);
    }
  }
});

test("handle nft metadata nil and populated encodings", (t) => {
  const clvm = new Clvm();

  const blank = new HandleNftMetadata(null, [], null, [], null, [], null);
  const blankProgram = clvm.handleNftMetadata(blank);
  t.is(toHex(blankProgram.serialize()), "80");
  t.deepEqual(blankProgram.parseHandleNftMetadata()?.displayName, null);
  t.deepEqual(blankProgram.parseHandleNftMetadata()?.imageUris, []);

  const imageHash = fromHex("11".repeat(32));
  const metadataHash = fromHex("22".repeat(32));
  const licenseHash = fromHex("33".repeat(32));
  const populated = new HandleNftMetadata(
    "alice",
    ["https://example.com/a.png"],
    imageHash,
    ["https://example.com/a.json"],
    metadataHash,
    ["https://example.com/license.txt"],
    licenseHash,
  );
  const populatedProgram = clvm.handleNftMetadata(populated);
  t.is(
    toHex(populatedProgram.serialize()),
    "ffff82646e85616c696365ffff75ff9968747470733a2f2f6578616d706c652e636f6d2f612e706e6780ffff68a01111111111111111111111111111111111111111111111111111111111111111ffff826d75ff9a68747470733a2f2f6578616d706c652e636f6d2f612e6a736f6e80ffff826d68a02222222222222222222222222222222222222222222222222222222222222222ffff826c75ff9f68747470733a2f2f6578616d706c652e636f6d2f6c6963656e73652e74787480ffff826c68a0333333333333333333333333333333333333333333333333333333333333333380",
  );

  const parsed = populatedProgram.parseHandleNftMetadata();
  t.is(parsed?.displayName, "alice");
  t.deepEqual(parsed?.imageUris, ["https://example.com/a.png"]);
  t.true(parsed !== null && bytesEqual(parsed.imageHash!, imageHash));
  t.deepEqual(parsed?.metadataUris, ["https://example.com/a.json"]);
  t.true(parsed !== null && bytesEqual(parsed.metadataHash!, metadataHash));
  t.deepEqual(parsed?.licenseUris, ["https://example.com/license.txt"]);
  t.true(parsed !== null && bytesEqual(parsed.licenseHash!, licenseHash));
});

test("hash a program that shares nodes", (t) => {
  const clvm = new Clvm();

  let program = clvm.nil();
  let hash = treeHashAtom(new Uint8Array());

  // Each pair contains the previous one twice, so this stands for a tree with 2^100 leaves
  for (let i = 0; i < 100; i++) {
    program = clvm.pair(program, program);
    hash = treeHashPair(hash, hash);
  }

  t.true(bytesEqual(program.treeHash(), hash));
  t.true(bytesEqual(program.puzzle().puzzleHash, hash));

  // The full tree is too large to write out
  t.throws(() => program.serialize());
  t.throws(() => program.unparse());

  t.is(clvm.pair(clvm.nil(), clvm.nil()).unparse(), "(())");
});

test("unparse values of every shape", (t) => {
  const clvm = new Clvm();

  for (const text of [
    "()",
    "1",
    "-1",
    '"hello"',
    "0x00",
    "0xffffffff",
    "(a (q . 2) (c 5 ()))",
    "(a (q 2 5) 1)",
    "(q 2 3 . 4)",
    "((a 5 7) (a 5 7) 2 . 9)",
    "(() ((())))",
  ]) {
    t.is(clvm.parse(text).unparse(), text);
  }

  // Each item is a level of the tree, so this would be too deep to write recursively.
  const items = 200_000;
  const list = clvm.deserialize(fromHex("ff80".repeat(items) + "80"));
  t.is(list.unparse(), `(${"() ".repeat(items - 1)}())`);
});

test("only parse values that can be serialized", (t) => {
  const clvm = new Clvm();

  // The list has the same value many times, and parsing it copies each of them
  const value = clvm.string("a".repeat(10_000));
  const repeat = (count: number) => clvm.list(Array(count).fill(value));

  const metadata = (count: number) =>
    clvm.list([clvm.pair(clvm.string("u"), repeat(count))]);
  t.is(metadata(100).parseNftMetadata()?.dataUris.length, 100);
  t.throws(() => metadata(1000).parseNftMetadata(), {
    message: /The NFT metadata is too large to parse \(more than 2 MB/,
  });

  t.is(metadata(100).parseHandleNftMetadata()?.imageUris.length, 100);
  t.throws(() => metadata(1000).parseHandleNftMetadata(), {
    message: /The handle NFT metadata is too large to parse/,
  });

  const merkleRoot = (count: number) =>
    clvm.pair(
      clvm.int(-13n),
      clvm.pair(clvm.atom(new Uint8Array(32)), repeat(count)),
    );
  t.is(merkleRoot(100).parseUpdateDatastoreMerkleRoot()?.memos.length, 100);
  t.throws(() => merkleRoot(1000).parseUpdateDatastoreMerkleRoot(), {
    message: /merkle root of a datastore is too large to parse/,
  });

  // The limit is on the entire value, even if the large part isn't something that would be copied
  const unknownKey = clvm.list([clvm.pair(clvm.string("other"), repeat(1000))]);
  t.throws(() => unknownKey.parseNftMetadata(), { message: /too large/ });
  t.throws(() => unknownKey.parseHandleNftMetadata(), { message: /too large/ });

  // The last memo isn't an atom, but finding that out would take copying more than the limit
  const lateMismatch = clvm.pair(
    clvm.int(-13n),
    clvm.pair(
      clvm.atom(new Uint8Array(32)),
      clvm.list([...Array(1000).fill(value), clvm.pair(value, value)]),
    ),
  );
  t.throws(() => lateMismatch.parseUpdateDatastoreMerkleRoot(), {
    message: /too large/,
  });
});

test("a large value of another type isn't an error", (t) => {
  const clvm = new Clvm();
  const value = clvm.string("a".repeat(10_000));

  for (const count of [100, 1000]) {
    const list = clvm.list(Array(count).fill(value));

    // The items aren't pairs, or the list doesn't end with nil
    for (const other of [
      list,
      clvm.pair(clvm.pair(clvm.string("u"), list), clvm.int(1n)),
      clvm.pair(clvm.pair(list, list), clvm.nil()),
    ]) {
      t.is(other.parseNftMetadata(), null);
      t.is(other.parseHandleNftMetadata(), null);
      t.is(other.parseUpdateDatastoreMerkleRoot(), null);
    }

    // The hash isn't 32 bytes, which is only required for the metadata of a handle
    const badHash = clvm.list([
      clvm.pair(clvm.string("h"), clvm.int(1n)),
      clvm.pair(clvm.string("other"), list),
    ]);
    t.is(badHash.parseHandleNftMetadata(), null);

    // A different opcode, a merkle root that isn't 32 bytes, and a memo that isn't an atom
    const root = clvm.atom(new Uint8Array(32));
    for (const other of [
      clvm.pair(clvm.int(-12n), clvm.pair(root, list)),
      clvm.pair(clvm.int(-13n), clvm.pair(clvm.int(1n), list)),
      clvm.pair(clvm.int(-13n), clvm.pair(root, clvm.pair(list, list))),
    ]) {
      t.is(other.parseUpdateDatastoreMerkleRoot(), null);
    }
  }
});

test("a single large atom of another type isn't an error", (t) => {
  const clvm = new Clvm();
  const large = clvm.atom(new Uint8Array(3_000_000));

  t.is(large.parseNftMetadata(), null);
  t.is(large.parseHandleNftMetadata(), null);
  t.is(large.parseUpdateDatastoreMerkleRoot(), null);

  // The hash of a handle's metadata, an opcode, and a merkle root all have a fixed size
  const hash = clvm.list([clvm.pair(clvm.string("h"), large)]);
  t.is(hash.parseHandleNftMetadata(), null);
  t.is(clvm.list([large]).parseUpdateDatastoreMerkleRoot(), null);
  t.is(
    clvm.list([clvm.int(-13n), large]).parseUpdateDatastoreMerkleRoot(),
    null,
  );
});

test("parse a value that's just small enough to be serialized", (t) => {
  const clvm = new Clvm();

  const metadata = (length: number) =>
    clvm.list([
      clvm.pair(
        clvm.string("u"),
        clvm.list([clvm.string("a".repeat(length))]),
      ),
    ]);
  const limit = 2_000_000;
  const length = limit - (metadata(limit - 100).serialize().length - (limit - 100));

  t.is(metadata(length).serialize().length, limit);
  t.is(metadata(length).parseNftMetadata()?.dataUris[0].length, length);
  t.is(metadata(length).parseHandleNftMetadata()?.imageUris[0].length, length);

  t.throws(() => metadata(length + 1).parseNftMetadata(), {
    message: /too large/,
  });
  t.throws(() => metadata(length + 1).parseHandleNftMetadata(), {
    message: /too large/,
  });
});

test("parse the memos of a p2 parent coin", (t) => {
  const clvm = new Clvm();
  const value = clvm.string("a".repeat(10_000));

  const parse = (count: number) => {
    const createCoin = clvm.createCoin(
      P2ParentCoin.puzzleHash(null),
      1n,
      clvm.list(Array(count).fill(value)),
    );
    const puzzle = clvm.pair(clvm.int(1n), clvm.list([createCoin])).puzzle();
    const coin = new Coin(new Uint8Array(32), puzzle.puzzleHash, 1n);
    return puzzle.parseChildP2Parent(coin, clvm.nil());
  };

  t.is(parse(100)?.p2ParentCoin.coin.amount, 1n);
  t.is(parse(100)?.memos.length, 100);
  t.throws(() => parse(1000), { message: /memos of the coin are too large/ });
});
