//! Local host/rpi-web ABI extension for registering Web UI plugins.
//!
//! Strictly append-only on `PluginApi` (v4 ABI): older plugins see a larger
//! `struct_size` and ignore the trailing slot; no existing offset changes.

use crate::{callbacks, FreeStringFn, PluginApi, StbString, StbStringRef};
use std::ffi::c_void;

/// Handle a JSON request from `/api/v1/extensions/<name>/api/...`.
pub type WebExtensionRequestFn = extern "C" fn(
    method: StbStringRef,
    path: StbStringRef,
    body: StbStringRef,
    user_data: *mut c_void,
    free_string: FreeStringFn,
) -> StbString;

/// Type of the trailing `PluginApi::register_web_extension` slot.
pub type RegisterWebExtensionFn = extern "C" fn(
    manifest_json: StbStringRef,
    handler: WebExtensionRequestFn,
    free_string: FreeStringFn,
    user_data: *mut c_void,
) -> i32;

/// The host's `free_string`, used to reclaim plugin-produced replies.
pub extern "C" fn free_string(value: StbString) {
    unsafe { callbacks::free_string(value) };
}

/// Safe helper for plugins to call the trailing slot with capability detection.
pub fn register_web_extension(
    api: &PluginApi,
    manifest_json: StbStringRef,
    handler: WebExtensionRequestFn,
    user_data: *mut c_void,
) -> i32 {
    let _ = api;
    let end = core::mem::offset_of!(PluginApi, register_web_extension)
        + core::mem::size_of::<usize>();
    if (api.struct_size as usize) < end {
        return -1;
    }
    match api.register_web_extension {
        Some(register) => register(manifest_json, handler, free_string, user_data),
        None => -1,
    }
}
