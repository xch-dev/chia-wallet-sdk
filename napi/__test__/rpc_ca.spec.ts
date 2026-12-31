import test from "ava";
import { Certificate, RpcClient } from "../index.js";

test("full node accepts PEM bytes through the CA factory", (t) => {
  const identity = Certificate.generate();
  const cert = Buffer.from(identity.certPem);
  const key = Buffer.from(identity.keyPem);
  const url = "https://node.example:8555";
  const rpc = RpcClient.localWithCaCert(url, cert, key, cert);
  t.is(rpc.baseUrl(), url);
  t.throws(() => RpcClient.localWithCaCert(url, cert, key, Buffer.from("bad")));
});
