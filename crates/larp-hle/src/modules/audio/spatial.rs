//! Windows spatial-audio diagnostics. Observe the real COM calls without
//! changing the requested buffer, stream arguments, event, or HRESULTs.

use std::cell::{Cell, RefCell};
use std::mem::offset_of;
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

use windows::Win32::Media::Audio::{
    IAudioClient, IAudioClient_Vtbl, IMMDevice_Vtbl, ISpatialAudioClient, ISpatialAudioClient_Vtbl,
    ISpatialAudioObjectBase_Vtbl, ISpatialAudioObjectRenderStream,
    ISpatialAudioObjectRenderStream_Vtbl, ISpatialAudioObjectRenderStreamBase_Vtbl,
    SpatialAudioObjectRenderStreamActivationParams, WAVEFORMATEX,
};
use windows::Win32::System::{Com::StructuredStorage::PROPVARIANT, Variant::VT_BLOB};
use windows::core::{GUID, Interface};

use super::{E_FAIL, Hook, Obj, release, table};
use crate::modules::audio::telemetry;

type Activate =
    unsafe extern "system" fn(Obj, *const GUID, u32, *const PROPVARIANT, *mut Obj) -> i32;
type ActivateStream =
    unsafe extern "system" fn(Obj, *const PROPVARIANT, *const GUID, *mut Obj) -> i32;
type Begin = unsafe extern "system" fn(Obj, *mut u32, *mut u32) -> i32;
type End = unsafe extern "system" fn(Obj) -> i32;
type ActivateObject = unsafe extern "system" fn(Obj, i32, *mut Obj) -> i32;
type GetBuffer = unsafe extern "system" fn(Obj, *mut *mut u8, *mut u32) -> i32;
type AddRef = unsafe extern "system" fn(Obj) -> u32;
type MixFormat = unsafe extern "system" fn(Obj, *mut *mut WAVEFORMATEX) -> i32;

const ACTIVATE: usize = offset_of!(IMMDevice_Vtbl, Activate) / size_of::<usize>();
const ACTIVATE_STREAM: usize =
    offset_of!(ISpatialAudioClient_Vtbl, ActivateSpatialAudioStream) / size_of::<usize>();
const MIX_FORMAT: usize = offset_of!(IAudioClient_Vtbl, GetMixFormat) / size_of::<usize>();
const BEGIN: usize = offset_of!(
    ISpatialAudioObjectRenderStreamBase_Vtbl,
    BeginUpdatingAudioObjects
) / size_of::<usize>();
const ACTIVATE_OBJECT: usize = offset_of!(
    ISpatialAudioObjectRenderStream_Vtbl,
    ActivateSpatialAudioObject
) / size_of::<usize>();
const GET_BUFFER: usize = offset_of!(ISpatialAudioObjectBase_Vtbl, GetBuffer) / size_of::<usize>();
const END: usize = offset_of!(
    ISpatialAudioObjectRenderStreamBase_Vtbl,
    EndUpdatingAudioObjects
) / size_of::<usize>();

static DEVICE: Hook = Hook::new();
static CLIENT: Hook = Hook::new();
static STREAM_BEGIN: Hook = Hook::new();
static STREAM_END: Hook = Hook::new();
static STREAM_OBJECT: Hook = Hook::new();
static OBJECT_BUFFER: Hook = Hook::new();

fn pcm_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var("LARP_AUDIO_SPATIAL_PCM").is_ok_and(|value| value.trim() == "1")
    })
}

// The rates are looked up at activation and when the render thread starts
// updating a stream. The small ring is bounded even across endpoint changes.
struct RecentRates {
    values: [(usize, u32); 8],
    next: usize,
}

impl RecentRates {
    const fn new() -> Mutex<Self> {
        Mutex::new(Self {
            values: [(0, 0); 8],
            next: 0,
        })
    }

    fn insert(&mut self, obj: Obj, rate: u32) {
        let key = obj as usize;
        if let Some(entry) = self.values.iter_mut().find(|(id, _)| *id == key) {
            entry.1 = rate;
        } else {
            self.values[self.next] = (key, rate);
            self.next = (self.next + 1) % self.values.len();
        }
    }

    fn get(&self, obj: Obj) -> u32 {
        self.values
            .iter()
            .find(|(id, _)| *id == obj as usize)
            .map_or(0, |(_, rate)| *rate)
    }
}

static ENDPOINT_RATE: Mutex<RecentRates> = RecentRates::new();
static STREAM_RATE: Mutex<RecentRates> = RecentRates::new();

pub(super) fn install(device: Obj) -> bool {
    // SAFETY: the probe passes its live IMMDevice.
    DEVICE.install(
        unsafe { table(device) },
        ACTIVATE,
        activate as Activate as usize,
    )
}

unsafe extern "system" fn activate(
    this: Obj,
    iid: *const GUID,
    context: u32,
    params: *const PROPVARIANT,
    out: *mut Obj,
) -> i32 {
    // SAFETY: this hook is installed only on IMMDevice::Activate.
    unsafe {
        let Some(address) = DEVICE.original(table(this)) else {
            return E_FAIL.0;
        };
        let original = std::mem::transmute::<usize, Activate>(address);
        let hr = original(this, iid, context, params, out);
        if hr >= 0
            && iid.as_ref() == Some(&ISpatialAudioClient::IID)
            && !out.is_null()
            && !(*out).is_null()
        {
            let rate = endpoint_rate(original, this, context);
            ENDPOINT_RATE
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(*out, rate);
            if !CLIENT.install(
                table(*out),
                ACTIVATE_STREAM,
                activate_stream as ActivateStream as usize,
            ) {
                tracing::warn!("audio spatial client: diagnostics hook unavailable");
            }
        }
        hr
    }
}

unsafe fn endpoint_rate(activate: Activate, device: Obj, context: u32) -> u32 {
    let mut audio_client = std::ptr::null_mut();
    // SAFETY: GetMixFormat on an IAudioClient from this same endpoint.
    unsafe {
        if activate(
            device,
            &IAudioClient::IID,
            context,
            std::ptr::null(),
            &mut audio_client,
        ) < 0
            || audio_client.is_null()
        {
            return 0;
        }
        let mix_format =
            std::mem::transmute::<usize, MixFormat>(*table(audio_client).add(MIX_FORMAT));
        let mut format = std::ptr::null_mut();
        let rate = if mix_format(audio_client, &mut format) >= 0 && !format.is_null() {
            (*format).nSamplesPerSec
        } else {
            0
        };
        if !format.is_null() {
            windows::Win32::System::Com::CoTaskMemFree(Some(format.cast()));
        }
        release(audio_client);
        rate
    }
}

#[derive(Default)]
struct Format {
    rate: u32,
    channels: u16,
    bits: u16,
    tag: u16,
    static_objects: u32,
    min_dynamic: u32,
    max_dynamic: u32,
}

unsafe fn stream_format(params: *const PROPVARIANT) -> Option<Format> {
    // SAFETY: a successful call for the ordinary render stream on this
    // interface accepts a VT_BLOB with the documented activation parameters.
    unsafe {
        let params = &*params.as_ref()?.Anonymous.Anonymous;
        if params.vt != VT_BLOB {
            return None;
        }
        let blob = params.Anonymous.blob;
        if (blob.cbSize as usize) < size_of::<SpatialAudioObjectRenderStreamActivationParams>()
            || blob.pBlobData.is_null()
        {
            return None;
        }
        let activation = blob
            .pBlobData
            .cast::<SpatialAudioObjectRenderStreamActivationParams>();
        let wave = std::ptr::addr_of!((*activation).ObjectFormat)
            .read_unaligned()
            .as_ref()?;
        Some(Format {
            rate: wave.nSamplesPerSec,
            channels: wave.nChannels,
            bits: wave.wBitsPerSample,
            tag: wave.wFormatTag,
            static_objects: ((*activation).StaticObjectTypeMask.0 as u32).count_ones(),
            min_dynamic: (*activation).MinDynamicObjectCount,
            max_dynamic: (*activation).MaxDynamicObjectCount,
        })
    }
}

unsafe extern "system" fn activate_stream(
    this: Obj,
    params: *const PROPVARIANT,
    iid: *const GUID,
    out: *mut Obj,
) -> i32 {
    // SAFETY: this hook is installed only on ISpatialAudioClient's slot.
    unsafe {
        let Some(address) = CLIENT.original(table(this)) else {
            return E_FAIL.0;
        };
        let original = std::mem::transmute::<usize, ActivateStream>(address);
        let hr = original(this, params, iid, out);
        if hr >= 0
            && iid.as_ref() == Some(&ISpatialAudioObjectRenderStream::IID)
            && !out.is_null()
            && !(*out).is_null()
        {
            let format = stream_format(params).unwrap_or_default();
            let endpoint_rate = ENDPOINT_RATE
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(this);
            STREAM_RATE
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(*out, format.rate);
            let end_hooked = STREAM_END.install(table(*out), END, end as End as usize);
            let observed =
                end_hooked && STREAM_BEGIN.install(table(*out), BEGIN, begin as Begin as usize);
            let pcm_observed = observed
                && pcm_enabled()
                && STREAM_OBJECT.install(
                    table(*out),
                    ACTIVATE_OBJECT,
                    activate_object as ActivateObject as usize,
                );
            tracing::info!(
                stream_rate = format.rate,
                endpoint_rate,
                channels = format.channels,
                bits = format.bits,
                format_tag = format.tag,
                static_objects = format.static_objects,
                min_dynamic = format.min_dynamic,
                max_dynamic = format.max_dynamic,
                observed,
                pcm_observed,
                "audio spatial stream activated"
            );
        }
        hr
    }
}

unsafe extern "system" fn activate_object(this: Obj, kind: i32, out: *mut Obj) -> i32 {
    // SAFETY: installed only on the recognized spatial render-stream slot.
    unsafe {
        let Some(address) = STREAM_OBJECT.original(table(this)) else {
            return E_FAIL.0;
        };
        let original = std::mem::transmute::<usize, ActivateObject>(address);
        let hr = original(this, kind, out);
        if hr >= 0
            && !out.is_null()
            && !(*out).is_null()
            && !OBJECT_BUFFER.install(table(*out), GET_BUFFER, get_buffer as GetBuffer as usize)
        {
            tracing::warn!("audio spatial object: PCM diagnostic hook unavailable");
        }
        hr
    }
}

struct ObjectBuffer {
    object: Obj,
    data: *const u8,
    len: usize,
}

impl Drop for ObjectBuffer {
    fn drop(&mut self) {
        // SAFETY: GetBuffer retained the object with AddRef on this thread.
        unsafe { release(self.object) };
    }
}

const MAX_OBJECTS: usize = 64;
const MAX_OBJECT_BYTES: usize = 16 * 1024;

struct PcmUpdate {
    stream: Obj,
    buffers: [Option<ObjectBuffer>; MAX_OBJECTS],
    incomplete: bool,
}

thread_local! {
    static PCM_UPDATE: RefCell<Option<PcmUpdate>> = const { RefCell::new(None) };
}

unsafe extern "system" fn get_buffer(this: Obj, data: *mut *mut u8, len: *mut u32) -> i32 {
    // SAFETY: from ISpatialAudioObject::GetBuffer, with its original arguments.
    let hr = unsafe {
        let Some(address) = OBJECT_BUFFER.original(table(this)) else {
            return E_FAIL.0;
        };
        let original = std::mem::transmute::<usize, GetBuffer>(address);
        original(this, data, len)
    };
    PCM_UPDATE.with(|cell| {
        let mut update = cell.borrow_mut();
        let Some(update) = update.as_mut() else {
            return;
        };
        if hr < 0 || data.is_null() || len.is_null() {
            update.incomplete = true;
            return;
        }
        // SAFETY: successful GetBuffer initializes both outputs.
        let (data, len) = unsafe { (data.read(), len.read() as usize) };
        if data.is_null() || len == 0 || len > MAX_OBJECT_BYTES {
            update.incomplete = true;
            return;
        }
        if let Some(same) = update
            .buffers
            .iter_mut()
            .flatten()
            .find(|buffer| buffer.object == this)
        {
            same.data = data;
            same.len = len;
        } else if let Some(slot) = update.buffers.iter_mut().find(|slot| slot.is_none()) {
            // SAFETY: IUnknown::AddRef in slot 1 retains the object until End.
            unsafe { std::mem::transmute::<usize, AddRef>(*table(this).add(1))(this) };
            *slot = Some(ObjectBuffer {
                object: this,
                data,
                len,
            });
        } else {
            update.incomplete = true;
        }
    });
    hr
}

#[derive(Clone, Copy)]
struct Cycle {
    stream: Obj,
    rate: u32,
    begin: Instant,
    period_us: u64,
    in_update: bool,
}

thread_local! {
    static CYCLE: Cell<Option<Cycle>> = const { Cell::new(None) };
}

fn period_us(rate: u32, frames: u32) -> u64 {
    (u64::from(frames) * 1_000_000)
        .checked_div(u64::from(rate))
        .unwrap_or(0)
}

unsafe extern "system" fn begin(this: Obj, available: *mut u32, frames: *mut u32) -> i32 {
    // SAFETY: the original and the out parameters belong to this COM method.
    let hr = unsafe {
        let Some(address) = STREAM_BEGIN.original(table(this)) else {
            return E_FAIL.0;
        };
        let original = std::mem::transmute::<usize, Begin>(address);
        original(this, available, frames)
    };
    if hr < 0 {
        telemetry::SPATIAL_BEGIN_ERROR.hit();
        return hr;
    }
    if frames.is_null() {
        return hr;
    }
    // SAFETY: the successful call initialized the frame count.
    let frames = unsafe { frames.read() };
    telemetry::SPATIAL_UPDATES.hit();
    if frames == 0 {
        telemetry::SPATIAL_ZERO_FRAMES.hit();
    }
    if pcm_enabled() {
        let next = PcmUpdate {
            stream: this,
            buffers: [const { None }; MAX_OBJECTS],
            incomplete: false,
        };
        let previous = PCM_UPDATE.with(|cell| cell.replace(Some(next)));
        drop(previous);
    }
    let now = Instant::now();
    CYCLE.with(|cell| {
        let same = cell.get().filter(|c| c.stream == this);
        let rate = same.map_or_else(
            || {
                STREAM_RATE
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(this)
            },
            |c| c.rate,
        );
        if let Some(previous) = same {
            let gap = now.saturating_duration_since(previous.begin).as_micros() as u64;
            if previous.period_us != 0 && gap > previous.period_us * 3 / 2 && gap < 1_000_000 {
                telemetry::SPATIAL_GAP.record(gap);
            }
        }
        let period_us = period_us(rate, frames);
        cell.set(Some(Cycle {
            stream: this,
            rate,
            begin: now,
            period_us,
            in_update: true,
        }));
    });
    hr
}

unsafe extern "system" fn end(this: Obj) -> i32 {
    let pcm = if pcm_enabled() {
        PCM_UPDATE.with(|cell| {
            let mut slot = cell.borrow_mut();
            if slot.as_ref().is_some_and(|cycle| cycle.stream == this) {
                slot.take()
            } else {
                None
            }
        })
    } else {
        None
    };
    // GetBuffer's pointer is valid only until End. Sample only completed
    // application writes in this opt-in diagnostic, before calling End.
    let zero = pcm
        .as_ref()
        .filter(|update| !update.incomplete && update.buffers[0].is_some())
        .map(|update| {
            update.buffers.iter().flatten().all(|buffer| {
                // SAFETY: this is the active pass, and GetBuffer supplied this
                // bounded range. Retained objects stay alive through End.
                unsafe { std::slice::from_raw_parts(buffer.data, buffer.len) }
                    .iter()
                    .all(|&byte| byte == 0)
            })
        });
    // SAFETY: this hook is installed only on the base render stream end slot.
    let hr = unsafe {
        let Some(address) = STREAM_END.original(table(this)) else {
            return E_FAIL.0;
        };
        let original = std::mem::transmute::<usize, End>(address);
        original(this)
    };
    drop(pcm);
    if let Some(zero) = zero.filter(|_| hr >= 0) {
        telemetry::SPATIAL_PCM_OBSERVED.hit();
        if zero {
            telemetry::SPATIAL_PCM_ZERO.hit();
        }
    }
    if hr < 0 {
        telemetry::SPATIAL_END_ERROR.hit();
    }
    CYCLE.with(|cell| {
        if let Some(mut cycle) = cell.get().filter(|c| c.stream == this && c.in_update) {
            let elapsed = cycle.begin.elapsed().as_micros() as u64;
            if cycle.period_us != 0 && elapsed > cycle.period_us {
                telemetry::SPATIAL_LATE_UPDATE.record(elapsed);
            }
            cycle.in_update = false;
            cell.set(Some(cycle));
        }
    });
    hr
}

#[cfg(test)]
#[test]
fn spatial_period_comes_from_the_stream_format_and_frames() {
    assert_eq!(period_us(48_000, 480), 10_000);
    assert_eq!(period_us(44_100, 441), 10_000);
    assert_eq!(period_us(48_000, 0), 0);
    assert_eq!(period_us(0, 480), 0);
}
