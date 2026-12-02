# rpi-node-discovery

Rust library for discovering and advertising rpi nodes over mDNS. It provides
`DiscoveryProvider`, `MdnsDiscoveryProvider`, and `MdnsAdvertisement` without
linking a native plugin entry point. `rpi-node` also exposes these APIs.

Each provider starts browsing on its first discovery request. Sequential requests
include still-live services and apply updates and withdrawals from mDNS. One
provider retains up to 128 observations.

Treat discovered endpoints as locators. Fetch the node's well-known discovery
document and apply the application's normal authentication and authorization.
