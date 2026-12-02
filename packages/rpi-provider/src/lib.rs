//! One optional provider package, one native plugin entry, independent identities.
pub mod antigravity;
pub mod codex;
pub mod deepseek;
mod inventory;
pub mod llama_cpp;
mod oauth;
mod opencode_go;
pub mod openrouter;
pub mod proxy;
mod registration;
mod transport;

/// The plugin entry. The allow covers the lint that `rpi_plugin_sdk::export_plugin!` expands
/// into, which this crate cannot change. The module keeps the allow off the rest of the crate.
#[allow(clippy::not_unsafe_ptr_arg_deref)]
mod entry {
    use crate::{
        antigravity, codex, deepseek, inventory, llama_cpp, oauth, opencode_go, openrouter, proxy,
    };

    // The shared-image Host provides registration lifecycle hooks. Legacy Hosts
    // still call the standard SDK entrypoint and can use isolated images.

    rpi_plugin_sdk::export_shared_plugin!(|api| {
        for register in [
            deepseek::register,
            openrouter::register,
            llama_cpp::register,
            proxy::register,
            antigravity::register,
            codex::register,
            opencode_go::register,
            oauth::register,
        ] {
            let result = register(api);
            if result != 0 {
                return result;
            }
        }
        inventory::register(api)
    });
}
