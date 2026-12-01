# rpi-node-discovery

Rust library for discovering and advertising rpi nodes over mDNS. It provides
`DiscoveryProvider`, `MdnsDiscoveryProvider`, and `MdnsAdvertisement` without
linking a native plugin entry point. `rpi-node` also exposes these APIs.

Treat discovered endpoints as locators. Fetch the node's well-known discovery
document and apply the application's normal authentication and authorization.
