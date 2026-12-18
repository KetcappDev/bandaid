//! The opt-in NGX Frame Warp provider. The native backend owns HUD compositing.
use std::ffi::c_void;
use windows::{
    Win32::Graphics::{Direct3D12::*, Dxgi::Common::DXGI_FORMAT},
    core::Interface,
};

use super::{READ, UAV, texture, transition};
use crate::dlss::{Map, Params, result_text, succeeded};

const NGX_FEATURE_LATEWARP: i32 = 15;

pub(super) struct NgxLatewarpBackend {
    handle: usize,
    params: usize,
    output: ID3D12Resource,
    size: [u32; 2],
    failed: bool,
    frame: u32,
}

impl NgxLatewarpBackend {
    pub fn new(size: [u32; 2], format: DXGI_FORMAT) -> Option<Self> {
        if crate::dlss::ngx().is_none() {
            tracing::warn!(
                "NGX frame warp unavailable on the initialized device; using native frame warp"
            );
            return None;
        }
        Some(Self {
            handle: 0,
            params: 0,
            output: texture(size, format, true, UAV)?,
            size,
            failed: false,
            frame: 0,
        })
    }

    pub fn output(&self) -> &ID3D12Resource {
        &self.output
    }

    fn make(&mut self, list: &ID3D12GraphicsCommandList, ngx: &crate::dlss::Ngx) -> bool {
        let mut params: *mut Params = std::ptr::null_mut();
        // SAFETY: allocations and feature creation take place under the NGX lock.
        let allocated = unsafe { (ngx.allocate)(&mut params) };
        if !succeeded(allocated) || params.is_null() {
            return false;
        }
        let map = Map {
            params,
            layout: ngx.layout,
        };
        map.set_u32(c"Latewarp.Output.Width", self.size[0]);
        map.set_u32(c"Latewarp.Output.Height", self.size[1]);
        let mut handle: *mut c_void = std::ptr::null_mut();
        let code =
            unsafe { (ngx.create)(list.as_raw(), NGX_FEATURE_LATEWARP, params, &mut handle) };
        if !succeeded(code) || handle.is_null() {
            tracing::warn!(result = %result_text(code), "NGX frame warp creation failed; using native frame warp");
            unsafe { (ngx.destroy)(params) };
            return false;
        }
        self.handle = handle as usize;
        self.params = params as usize;
        true
    }

    pub fn evaluate(
        &mut self,
        list: &ID3D12GraphicsCommandList,
        source: &ID3D12Resource,
        depth: &ID3D12Resource,
        matrices: &ID3D12Resource,
        render: [u32; 2],
        inverted: bool,
    ) -> bool {
        if self.failed {
            return false;
        }
        let Some(ngx) = crate::dlss::ngx() else {
            return false;
        };
        let _guard = crate::dlss::lock();
        if self.handle == 0 && !self.make(list, ngx) {
            self.failed = true;
            return false;
        }
        let map = Map {
            params: self.params as *mut Params,
            layout: ngx.layout,
        };
        map.set_resource(c"Latewarp.HudlessColor", source.as_raw());
        map.set_resource(c"Depth", depth.as_raw());
        map.set_resource(c"Output", self.output.as_raw());
        map.set_resource(c"Latewarp.MatrixBuffer", matrices.as_raw());
        map.set_u32(c"Latewarp.Depth.Subrect.Base.X", 0);
        map.set_u32(c"Latewarp.Depth.Subrect.Base.Y", 0);
        map.set_u32(c"Latewarp.Depth.Subrect.Width", render[0]);
        map.set_u32(c"Latewarp.Depth.Subrect.Height", render[1]);
        map.set_i32(c"Latewarp.DepthInverted", i32::from(inverted));
        map.set_i32(c"Latewarp.IsRenderedFrame", 0);
        map.set_u32(c"Latewarp.EvalFlags", 0);
        map.set_u32(c"Latewarp.UsePremultiplyUIAlpha", 0);
        self.frame = self.frame.wrapping_add(1);
        map.set_u32(c"Latewarp.FrameID", self.frame);
        // SAFETY: live resources in the provider's expected states and a fence-owned matrix slot.
        let result = unsafe {
            (ngx.evaluate)(
                list.as_raw(),
                self.handle as *const c_void,
                map.params,
                std::ptr::null(),
            )
        };
        if !succeeded(result) {
            tracing::warn!(result = %result_text(result), "NGX frame warp evaluation failed; using native frame warp");
            self.failed = true;
            return false;
        }
        // SAFETY: the native compositor reads this output next on the same list.
        unsafe { list.ResourceBarrier(&[transition(&self.output, UAV, READ)]) };
        true
    }
}

impl Drop for NgxLatewarpBackend {
    fn drop(&mut self) {
        if self.handle == 0 {
            return;
        }
        if let Some(ngx) = crate::dlss::ngx() {
            let _guard = crate::dlss::lock();
            // SAFETY: the presenter waited for all lists referring to this feature before dropping it.
            unsafe {
                (ngx.release)(self.handle as *mut c_void);
                (ngx.destroy)(self.params as *mut Params);
            }
        }
    }
}
