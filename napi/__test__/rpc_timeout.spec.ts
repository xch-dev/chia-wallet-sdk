import test from "ava";
import { createServer } from "node:http";
import { createServer as tcpServer } from "node:net";
import { Certificate, RpcClient } from "../index.js";

test("HTTP timeout covers the response body", async (t) => {
  let requests = 0;
  const server = createServer((_, res) => {
    if (++requests === 1) {
      res.writeHead(400);
      res.end(JSON.stringify({ success: false, error: "rejected" }));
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
    t.timeout(5000);
    await t.throwsAsync(rpc.withTimeout(0.5).getNetworkInfo(), {
      message: /timed out/,
    });
    t.is(requests, 2);
  } finally {
    server.closeAllConnections();
    server.close();
  }
});

test("full node timeout covers TLS negotiation", async (t) => {
  const identity = Certificate.generate();
  const server = tcpServer((socket) => socket.resume());
  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
  try {
    const addr = server.address();
    if (!addr || typeof addr === "string") throw new Error("Missing port");
    const rpc = RpcClient.localWithUrl(
      `https://127.0.0.1:${addr.port}`,
      Buffer.from(identity.certPem),
      Buffer.from(identity.keyPem),
    );
    t.timeout(5000);
    await t.throwsAsync(rpc.withTimeout(0.5).getNetworkInfo(), {
      message: /timed out/,
    });
    // The connection limit also applies when the request deadline is longer.
    t.timeout(20000);
    const started = Date.now();
    await t.throwsAsync(rpc.withTimeout(30).getNetworkInfo(), {
      message: /timed out/,
    });
    t.true(Date.now() - started >= 9000);
  } finally {
    server.close();
  }
});
