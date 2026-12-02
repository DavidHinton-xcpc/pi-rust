# rpi-node

Native extension for `rpi --node` and Rust library for node lifecycle and discovery.

## Usage

Install a plugin-enabled release with `rpi install rpi-node`. To run a local
build, pass its shared library with `rpi --extension <library> --node`.

```sh
rpi --node
rpi --node=discovery
rpi --node=help
```

The built-in discovery node emits one validated `node_ready` JSONL frame on
stdout and runs until piped stdin closes or the host stops. In a terminal, use
Ctrl+C to stop. Diagnostics go to stderr.
Its manifest advertises stdio discovery with an empty capability list.
Each discovery start generates a fresh owner epoch and reuses the node ID stored in
`~/.rpi/agent/node/identity.json`. The identity must be a regular JSON file of
at most 4 KiB. Set `RPI_CODING_AGENT_DIR` to an absolute path to choose another
agent directory. The normal rpi model setup applies.
Run other service modes such as `--http`, `--mcp`, and `--acp` in separate
processes because the node claims exclusive stdio.

## Supervised local services

Desktop launchers can invoke `rpi --node=service` with an absolute path to a
trusted, installed service executable in `RPI_NODE_SERVICE_EXECUTABLE`. The
launcher sends a single 64-character hexadecimal control token followed by a
newline on piped stdin and keeps the pipe open for the service lifetime.
`rpi-node` starts the executable with `--rpi-node-service` and passes the token
through a private stdin pipe. When it observes launcher EOF during handoff, it
cancels startup before launching the executable.

The supervisor writes a `node_service` frame with protocol `rpi-node` and
version `1` after handing off the token. The service writes one `node_ready`
frame once its listeners and state are ready. The supervisor validates the
frame and forwards the service's identity, bindings and capabilities. The
service owns those listeners and must use stderr for diagnostics. It should
release its listeners, state and any children when stdin closes.

On launcher EOF or host shutdown, the supervisor closes the service's stdin
and waits up to 11 seconds before terminating and reaping the service
process. The launcher retains ownership of final process-tree cleanup if a
service or the supervisor is unresponsive. Startup without a valid ready
frame and unexpected service exit return a nonzero status. RpiWork uses this
mode to expose its existing workspace and sharing controls through its private
loopback interface.

## Rust API

The Rust library exposes `NodeHost`, `NodeIdentityStore`, bounded ready-frame
encoding and decoding, protocol adapter registration, and discovery providers.
Implement `NodeExtension` and `NodeInstance` to supply domain behavior. Keep
one `NodeHost` per node and pass its instance to the required protocol adapters.
Use `default-features = false` for library-only builds. When building several
plugins together, Cargo can unify the `plugin` feature across their dependencies.
Other plugins that only need discovery can depend directly on `rpi-node-discovery`.

## LAN discovery for Rust callers

`MdnsDiscoveryProvider` browses `_rpi-node._tcp.local.` and returns bounded,
normalized observations. It can also publish an HTTP endpoint using the same
mDNS daemon:

```rust,no_run
use rpi_node::{DiscoveryProvider, MdnsDiscoveryProvider, MDNS_SERVICE_TYPE};
use rpi_node_core::NodeIdentity;

let mdns = MdnsDiscoveryProvider::new()?;
let identity = NodeIdentity {
    node_id: "node-1".into(),
    owner_epoch: "epoch-1".into(),
};
let _advertisement = mdns.publish_http(&identity, 8080)?;
let observations = mdns.discover(MDNS_SERVICE_TYPE).await?;
```

The advertisement contains only the service type, HTTP port, discovery path,
node identity and owner epoch. It does not contain credentials or capability
payloads. The caller must keep the `MdnsAdvertisement` alive, fetch
`/.well-known/rpi-node` from each observation, and then apply normal HTTP
authentication and authorization. mDNS is a locator, not a trust decision.

The caller chooses when to create the provider and which HTTP port to advertise.
`publish_http` supplies a deterministic `.local.` hostname, and `publish` accepts
an explicit hostname.

## Verification

Build the library with `cargo build --locked -p rpi-node --lib`. Run
`python3 packages/rpi-node/tests/native_smoke.py <rpi> <library>` to verify the
real host's flag handling, readiness, stable identity and EOF shutdown. On
Unix this also exercises service handoff, readiness relay and cleanup.
