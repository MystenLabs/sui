# Live observer allowlist

When consensus observer serving is enabled (`consensus-config.parameters.observer.server_port`),
the node's existing loopback admin HTTP server provides these operations:

```sh
curl 'http://127.0.0.1:1337/observer-allowlist'
curl -X POST 'http://127.0.0.1:1337/observer-allowlist?public_key=<hex-encoded-Ed25519-network-public-key>'
curl -X DELETE 'http://127.0.0.1:1337/observer-allowlist?public_key=<hex-encoded-Ed25519-network-public-key>'
```

Use your configured admin port in place of `1337`. These operations apply both to
validators and to observer nodes that serve other observers. Do not expose the admin
server remotely.

The list response contains the effective mode and sorted, hex-encoded keys:

```json
{"mode":"restricted","keys":["<public-key>"]}
```

- At startup, an empty YAML allowlist retains the existing allow-all behavior:
  `{"mode":"allow_all","keys":[]}`.
- The first runtime addition switches allow-all to restricted mode containing only
  that key. Adding an existing key succeeds without changing membership.
- Removing an absent key succeeds. Removal in allow-all mode leaves allow-all in
  effect; it does not create an exclusion list.
- Removing the last restricted key leaves `{"mode":"restricted","keys":[]}`.
  **This denies all new admissions. It does not restore allow-all.** Add a key to
  admit it again. The API does not provide an operation to restore allow-all.
- Mutations are serialized so concurrent requests do not lose updates. With
  observer serving enabled, POST/DELETE requests with an invalid hex or Ed25519
  public key, or without `public_key`, return HTTP 400 without changing state.
  When serving is disabled, GET requests and POST/DELETE requests that include
  `public_key` return HTTP 503. POST/DELETE requests without `public_key` return
  HTTP 400 during request parsing, regardless of observer-serving state.

The policy is checked during a new TLS handshake. Observer listeners disable TLS
session resumption so a reconnect cannot bypass updated admission rules. A handshake
whose admission check races a mutation may complete under the earlier policy.
**Removal affects future admissions only. Existing connections and streams may
continue**, including new RPCs over an established connection. Other customers are
not disconnected. Immediate blocking requires external network enforcement that
also covers established traffic, not only new connections.

Both additions and removals are runtime-only. They survive consensus epoch
transitions, but **do not survive a process restart**. The API does not write YAML
or any persistent storage.

Maintain the YAML allowlist manually to express the policy you want after restart.
Restarting reloads YAML and can reauthorize keys removed at runtime. In particular,
an empty restricted runtime list denies everyone, whereas restarting with an empty
YAML list allows everyone. Existing handling of invalid startup YAML keys is
unchanged: invalid entries are logged and skipped, and an empty parsed set allows
everyone.
