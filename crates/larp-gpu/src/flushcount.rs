//! Remake (`apps/larp`'s `remake.rs`): the entries through which the title's slot binder for a buffer, made
//! ours, hands its view to the layer.

/// Remake (`apps/larp`'s `remake.rs`): the title's slot binder for a buffer, made ours, hands the view over here in
/// place of the device's method (`crate::descriptor::placed_buffer`).
pub fn placed_buffer(resource: &[u32; 14], desc: &[u32; 16], handle: u64, size: u64, stride: u32, format: u8, check: bool) {
    crate::descriptor::placed_buffer(resource, desc, handle, size, stride, format, check);
}

/// Remake (`LARP_REMAKE_ADDRESS`): the binder's buffer by its address alone
/// (`crate::descriptor::placed_bytes`); false if it has to go through [`placed_buffer`].
pub fn placed_bytes(handle: u64, address: u64, size: u64, stride: u32, format: u8) -> bool {
    crate::descriptor::placed_bytes(handle, address, size, stride, format)
}
