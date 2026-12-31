# Migrating full node RPC connections

Before upgrading, inventory uses of `FullNodeClient::with_base_url` and
`RpcClient.localWithUrl` (Python `local_with_url`). Use the final HTTPS URL
directly. Full node clients now reject plaintext requests and do not follow
redirects. Coinset and daemon connections are unchanged.

* For a local node, `new` / `local` still works. Only localhost and loopback
  IP addresses skip server verification. This trusts other processes on the
  same machine. Use the CA constructor below for verification even locally.
* For a remote server with a trusted certificate matching the URL host,
  keep the existing constructor.
* For a remote Chia node with a private CA, obtain its **public** PEM
  certificate (`config/ssl/ca/private_ca.crt`) over a trusted channel and
  verify its fingerprint with the operator. Never copy the CA key or use
  the shared Chia network CA. Deploy the certificate with your application
  before switching constructors in the upgrade.

```rust
let ca = std::fs::read("private_ca.crt")?;
let client = FullNodeClient::with_ca_cert(url, &cert, &key, &ca)?;
client.get_network_info().await?;
```

Pass the same four arguments (URL and three PEM byte arrays) to
`RpcClient.localWithCaCert` in Node, `RpcClient.local_with_ca_cert` in
Python, or the corresponding UniFFI factory. Browser WASM has no full node
client.

The CA constructor trusts only the supplied CA and skips hostname matching
because standard Chia certificates do not name the host. Any valid server
certificate under that CA can represent the node. Use a dedicated CA when
that distinction matters. Test a read-only call in staging before rollout,
including rejection with an unrelated CA. Coordinate CA replacement with
node rotation and rebuild the client with the new certificate.
