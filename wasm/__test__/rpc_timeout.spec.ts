import test from "ava";
import { createServer } from "node:http";
import { RpcClient } from "../pkg/chia_wallet_sdk_wasm.js";

test("HTTP timeout covers the response body", async (t) => {
  let requests = 0;
  const server = createServer((_, res) => {
    if (++requests === 1) {
      res.writeHead(400);
      res.end(JSON.stringify({ success: false, error: "rejected" }));
      return;
    }
    if (requests === 2) {
      res.end(JSON.stringify({ success: "reqwest::errors::TimedOut" }));
      return;
    }
    res.writeHead(200);
    res.write("{");
  });
  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
  try {
    const addr = server.address();
    if (!addr || typeof addr === "string") throw new Error("Missing port");
    const rpc = new RpcClient(`http://127.0.0.1:${addr.port}`);
    t.throws(() => rpc.withTimeout(-1));
    const result = await rpc.getNetworkInfo();
    t.is(result.error, "rejected");
    await t.throwsAsync(rpc.getNetworkInfo(), { message: /decoding/ });
    t.timeout(5000);
    await t.throwsAsync(rpc.withTimeout(0.5).getNetworkInfo(), {
      message: /timed out/,
    });
    t.is(requests, 3);
  } finally {
    server.closeAllConnections();
    server.close();
  }
});
