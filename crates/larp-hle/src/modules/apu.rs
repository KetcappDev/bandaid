//! The console's audio decoder (`xapu.dll`): Opus packets in, float PCM out,
//! and its sample-rate converter (Opus decoded then converted, or float PCM
//! converted), driven by a pitch that ramps toward a target.
//!
//! A title connects once for one kind of processing, gets a block of memory
//! for its packets and output, and then queues per-stream commands
//! (activate, process, reset, deactivate) and dequeues one result per
//! command. We decode each command when it is queued, so its result is ready
//! at once; the order of results is the order of commands.
#![allow(non_snake_case)]
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::alloc::Layout;
use std::collections::VecDeque;
use std::ffi::c_void;
use std::sync::{Arc, Condvar, Mutex, OnceLock};

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
use windows_sys::Win32::System::Threading::{CreateEventW, SetEvent};

fn parse_opt_toggle(raw: Option<&str>) -> Option<bool> {
    let v = raw?.trim();
    if v.is_empty() {
        return None;
    }
    if v == "1"
        || v.eq_ignore_ascii_case("true")
        || v.eq_ignore_ascii_case("on")
        || v.eq_ignore_ascii_case("yes")
    {
        Some(true)
    } else if v == "0"
        || v.eq_ignore_ascii_case("false")
        || v.eq_ignore_ascii_case("off")
        || v.eq_ignore_ascii_case("no")
    {
        Some(false)
    } else {
        None
    }
}

/// Whether `LARP_APU_AHEAD=1` explicitly requested low-priority async offload
/// (default OFF; `=1` enables async offload at `THREAD_PRIORITY_BELOW_NORMAL`,
/// `=0` disables async offload when `LARP_ASYNC_OPUS` is unset).
fn apu_ahead_override() -> Option<bool> {
    static OVERRIDE: OnceLock<Option<bool>> = OnceLock::new();
    *OVERRIDE.get_or_init(|| parse_opt_toggle(std::env::var("LARP_APU_AHEAD").ok().as_deref()))
}

/// Runtime toggle for offloading `PROCESS` commands onto a 2-worker async Opus
/// pool (`LARP_APU_AHEAD=1|0` overrides; otherwise `LARP_ASYNC_OPUS=0` forces
/// synchronous decode on the caller thread).
fn async_opus_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let ahead = apu_ahead_override();
        let on = if let Some(v) = ahead {
            v
        } else {
            !matches!(
                std::env::var("LARP_ASYNC_OPUS")
                    .ok()
                    .map(|v| v.trim().to_ascii_lowercase())
                    .as_deref(),
                Some("0" | "false" | "off" | "no")
            )
        };
        tracing::info!(
            async_opus = on,
            apu_ahead = ?ahead,
            "audio decoder: async Opus worker pool (LARP_APU_AHEAD / LARP_ASYNC_OPUS)"
        );
        on
    })
}

struct OpusJob {
    conn: usize,
    stream_idx: usize,
    stream: Arc<Mutex<Stream>>,
    id: CommandId,
    command: Process,
    options: u32,
    process: u32,
    chunk: usize,
}

// SAFETY: `XApuDisconnect` drains `total_in_flight == 0` before releasing
// `Connection` and its memory; raw pointers in `command` stay valid until then.
unsafe impl Send for OpusJob {}

struct WorkerQueue {
    jobs: Mutex<VecDeque<OpusJob>>,
    cv: Condvar,
}

static OPUS_POOL: OnceLock<[Arc<WorkerQueue>; 2]> = OnceLock::new();

fn opus_pool() -> &'static [Arc<WorkerQueue>; 2] {
    OPUS_POOL.get_or_init(|| {
        std::array::from_fn(|idx| {
            let q = Arc::new(WorkerQueue {
                jobs: Mutex::new(VecDeque::new()),
                cv: Condvar::new(),
            });
            let q_bg = Arc::clone(&q);
            let _ = std::thread::Builder::new()
                .name(format!("larp-opus-{idx}"))
                .spawn(move || opus_worker(q_bg));
            q
        })
    })
}

fn opus_worker(q: Arc<WorkerQueue>) {
    let (_audio_class, deadline) = super::audio::deadline_worker_start("Opus", apu_ahead_override() == Some(true));
    // `LARP_AUDIO_PLACE=slow`, off by default: the audio helper keeps its level and prefers the host's lowest
    // efficiency class (nothing on a host of one class).
    larp_gpu::audio_helper_place();
    loop {
        let job = {
            let mut jobs = q.jobs.lock().unwrap_or_else(|e| e.into_inner());
            while jobs.is_empty() {
                jobs = q.cv.wait(jobs).unwrap_or_else(|e| e.into_inner());
            }
            jobs.pop_front().unwrap()
        };
        let _policy = (!deadline).then(|| larp_core::thread_policy::apply_background_thread("larp-opus"));
        let mut result = ApuResult {
            id: job.id,
            state: 0,
            state_data: 0,
            usec: 0,
            error: S_OK,
            frames: 0,
            output_length: 0,
            output: std::ptr::null_mut(),
            pitch: 1.0,
            input_length: 0,
            input: std::ptr::null(),
        };
        {
            let mut s = job.stream.lock().unwrap_or_else(|e| e.into_inner());
            match &mut *s {
                Stream { decoder: Some(d), converter: None, pcm } => {
                    process(d, pcm, job.options, &job.command, &mut result);
                }
                s => s.convert(job.options, job.chunk, &job.command, &mut result),
            }
        }
        #[cfg(feature = "diagnostics")]
        opus_log(job.conn as *const Connection, job.stream_idx, Some(result.frames));
        report(&job.id, job.process, &result);
        // SAFETY: `XApuDisconnect` waits for `total_in_flight == 0` before freeing `Connection`.
        let connection = unsafe { &*(job.conn as *const Connection) };
        let notify_done = {
            let mut state = lock(connection);
            state.results.push_back(result);
            state.in_flight[job.stream_idx] -= 1;
            state.total_in_flight -= 1;
            state.in_flight[job.stream_idx] == 0 || state.total_in_flight == 0
        };
        if notify_done {
            connection.done_cv.notify_all();
        }
        if job.id.options & SIGNAL != 0 && !connection.event.is_null() {
            // SAFETY: valid event owned by `connection` (alive until disconnect).
            unsafe { SetEvent(connection.event) };
        }
    }
}

/// Runtime toggle for native SIMD C `libopus` (`LARP_NATIVE_OPUS=0` falls back
/// to pure-Rust `opus-pure` for clean A/B benchmarking).
#[cfg(native_opus)]
fn use_native_opus() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = !matches!(
            std::env::var("LARP_NATIVE_OPUS").ok().as_deref().map(str::trim),
            Some("0" | "false" | "off" | "no")
        );
        tracing::info!(native_opus = on, "audio decoder: Opus backend selected");
        on
    })
}

#[cfg(native_opus)]
mod native_opus {
    use std::ffi::c_void;

    const OPUS_OK: i32 = 0;
    const OPUS_RESET_STATE: i32 = 4028;

    unsafe extern "C" {
        fn opus_decoder_create(fs: i32, channels: i32, error: *mut i32) -> *mut c_void;
        fn opus_decoder_destroy(st: *mut c_void);
        fn opus_decode_float(
            st: *mut c_void,
            data: *const u8,
            len: i32,
            pcm: *mut f32,
            frame_size: i32,
            decode_fec: i32,
        ) -> i32;
        fn opus_decoder_ctl(st: *mut c_void, request: i32, ...) -> i32;
    }

    pub struct NativeOpusDecoder {
        raw: *mut c_void,
        channels: usize,
    }

    // SAFETY: each libopus decoder state is self-contained and only accessed
    // under the owning `Connection::state` mutex.
    unsafe impl Send for NativeOpusDecoder {}

    impl NativeOpusDecoder {
        pub fn new(sample_rate: i32, channels: usize) -> Result<Self, i32> {
            let mut err = 0i32;
            // SAFETY: libopus allocates an independent decoder state.
            let raw = unsafe { opus_decoder_create(sample_rate, channels as i32, &mut err) };
            if raw.is_null() || err != OPUS_OK {
                if !raw.is_null() {
                    unsafe { opus_decoder_destroy(raw) };
                }
                return Err(err);
            }
            Ok(Self { raw, channels })
        }

        #[inline]
        pub fn channels(&self) -> usize {
            self.channels
        }

        #[inline]
        pub fn decode(&mut self, packet: &[u8], max_frames: usize, pcm: &mut [f32]) -> Result<usize, i32> {
            debug_assert!(pcm.len() >= max_frames * self.channels);
            let (ptr, len) = if packet.is_empty() {
                (std::ptr::null(), 0)
            } else {
                (packet.as_ptr(), packet.len() as i32)
            };
            // SAFETY: `self.raw` is valid; `pcm` holds at least `max_frames * channels` f32s.
            let n = unsafe { opus_decode_float(self.raw, ptr, len, pcm.as_mut_ptr(), max_frames as i32, 0) };
            if n < 0 { Err(n) } else { Ok(n as usize) }
        }

        pub fn reset_state(&mut self) -> Result<(), i32> {
            // SAFETY: `OPUS_RESET_STATE` takes no varargs.
            let r = unsafe { opus_decoder_ctl(self.raw, OPUS_RESET_STATE) };
            if r == OPUS_OK { Ok(()) } else { Err(r) }
        }
    }

    impl Drop for NativeOpusDecoder {
        fn drop(&mut self) {
            if !self.raw.is_null() {
                // SAFETY: created by `opus_decoder_create`.
                unsafe { opus_decoder_destroy(self.raw) };
            }
        }
    }
}

enum OpusKind {
    #[cfg(native_opus)]
    Native(native_opus::NativeOpusDecoder),
    Pure(opus_pure::OpusDecoder),
}

impl OpusKind {
    #[inline]
    fn channels(&self) -> usize {
        match self {
            #[cfg(native_opus)]
            Self::Native(d) => d.channels(),
            Self::Pure(d) => d.channels(),
        }
    }

    #[inline]
    fn decode(&mut self, packet: &[u8], max_frames: usize, pcm: &mut [f32]) -> Result<usize, ()> {
        match self {
            #[cfg(native_opus)]
            Self::Native(d) => d.decode(packet, max_frames, pcm).map_err(|_| ()),
            Self::Pure(d) => d.decode(packet, max_frames, pcm).map_err(|_| ()),
        }
    }

    fn reset_state(&mut self) -> Result<(), ()> {
        match self {
            #[cfg(native_opus)]
            Self::Native(d) => d.reset_state().map_err(|_| ()),
            Self::Pure(d) => d.reset_state().map_err(|_| ()),
        }
    }
}

/// A stream's decoder. `LARP_OPUS_CACHE`: with it the chain of every packet it was given since it was made or
/// reset (its state is a function of exactly those packets), and the packets whose output came from the cache and
/// which it has not decoded yet.
struct OpusDecoder {
    kind: OpusKind,
    sample_rate: i32,
    chain: u64,
    skipped: Vec<Box<[u8]>>,
}

impl OpusDecoder {
    fn new(sample_rate: i32, channels: usize) -> Result<Self, ()> {
        let wrap = |kind| OpusDecoder { kind, sample_rate, chain: opus_cache::start(sample_rate), skipped: Vec::new() };
        #[cfg(native_opus)]
        if use_native_opus() {
            return native_opus::NativeOpusDecoder::new(sample_rate, channels)
                .map(OpusKind::Native)
                .map(wrap)
                .map_err(|_| ());
        }
        opus_pure::OpusDecoder::new(sample_rate, channels)
            .map(OpusKind::Pure)
            .map(wrap)
            .map_err(|_| ())
    }

    #[inline]
    fn channels(&self) -> usize {
        self.kind.channels()
    }

    #[inline]
    fn decode(&mut self, packet: &[u8], max_frames: usize, pcm: &mut [f32]) -> Result<usize, ()> {
        if opus_cache::on() {
            return opus_cache::decode(self, packet, max_frames, pcm);
        }
        self.kind.decode(packet, max_frames, pcm)
    }

    fn reset_state(&mut self) -> Result<(), ()> {
        self.chain = opus_cache::start(self.sample_rate);
        self.skipped.clear();
        self.kind.reset_state()
    }
}

/// `LARP_OPUS_CACHE=1` (off by default): decoded output kept by the whole chain of packets a decoder was given
/// since its reset. The title decodes the same sounds again and again (about half of the packets
/// came after exactly the same packets since the decoder's reset as a packet decoded before). A decoder's state is a function of those packets alone, so the kept samples are bit for bit what a decode
/// would give (test `the_opus_cache_gives_what_a_decode_gives` below). A packet served from the cache is not decoded; its bytes are
/// kept on the decoder and decoded, samples thrown away, before its next real decode (a sound that plays again as
/// it played before is not decoded at all; one that departs from it pays those decodes once, where it departs).
/// Kept up to `LARP_OPUS_CACHE_MB` (default 256), oldest out first.
mod opus_cache {
    use super::OpusDecoder;
    use std::collections::{HashMap, VecDeque};
    use std::hash::{Hash, Hasher};
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
    use std::sync::{Mutex, OnceLock};

    struct Entry {
        packet: Box<[u8]>,
        pcm: Box<[f32]>,
        frames: usize,
        max_frames: usize,
    }

    struct Kept {
        by_chain: HashMap<u64, Entry>,
        order: VecDeque<u64>,
        bytes: usize,
    }

    static KEPT: Mutex<Option<Kept>> = Mutex::new(None);
    /// Served from the cache, decoded and kept, packets decoded again to bring a decoder up to date, entries
    /// put out for room.
    pub(super) static N: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
    /// A decoder's skipped packets past this are decoded at once (memory of a stream that never departs).
    const SKIPPED_MOST: usize = 1 << 14;

    pub(super) fn on() -> bool {
        static ON: OnceLock<bool> = OnceLock::new();
        *ON.get_or_init(|| {
            let on = std::env::var("LARP_OPUS_CACHE").is_ok_and(|v| v.trim() == "1");
            if on {
                tracing::info!(mb = budget() >> 20, "audio decoder: Opus output kept by the packets before it (LARP_OPUS_CACHE)");
            }
            on
        })
    }

    fn budget() -> usize {
        static MB: OnceLock<usize> = OnceLock::new();
        *MB.get_or_init(|| std::env::var("LARP_OPUS_CACHE_MB").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(256)) << 20
    }

    /// The chain of a decoder of `sample_rate` given no packet yet.
    pub(super) fn start(sample_rate: i32) -> u64 {
        0x6f70_7573_0000_0000 | u64::from(sample_rate as u32)
    }

    /// The chain after `packet` for a decoder whose chain is `chain` (with its channel count).
    fn next(chain: u64, packet: &[u8], channels: usize) -> u64 {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        (chain, channels, packet.len()).hash(&mut h);
        packet.hash(&mut h);
        h.finish()
    }

    /// Says the counts now and then (every 4096th packet kept).
    fn say() {
        let n: [u64; 4] = std::array::from_fn(|i| N[i].load(Relaxed));
        tracing::info!(
            "bandaid opus cache (LARP_OPUS_CACHE), since the start: served from the cache {}, decoded and kept {}, decoded \
             again to bring a decoder up to date {}, entries put out for room {}",
            n[0],
            n[1],
            n[2],
            n[3]
        );
    }

    /// Decodes `packet` for `d` into `pcm` (frames returned), or gives the kept samples of the same chain.
    pub(super) fn decode(d: &mut OpusDecoder, packet: &[u8], max_frames: usize, pcm: &mut [f32]) -> Result<usize, ()> {
        let channels = d.channels();
        let chain = next(d.chain, packet, channels);
        {
            let kept = KEPT.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(e) = kept.as_ref().and_then(|k| k.by_chain.get(&chain))
                && *e.packet == *packet
                && e.max_frames == max_frames
                && e.pcm.len() <= pcm.len()
                && d.skipped.len() < SKIPPED_MOST
            {
                pcm[..e.pcm.len()].copy_from_slice(&e.pcm);
                let frames = e.frames;
                drop(kept);
                d.skipped.push(packet.into());
                d.chain = chain;
                N[0].fetch_add(1, Relaxed);
                return Ok(frames);
            }
        }
        // Up to date first: the packets served from the cache, decoded in their order.
        if !d.skipped.is_empty() {
            let skipped = std::mem::take(&mut d.skipped);
            for p in &skipped {
                // (Each decoded before, when its samples were kept: the same outcome now.)
                let _ = d.kind.decode(p, max_frames, pcm);
            }
            N[2].fetch_add(skipped.len() as u64, Relaxed);
        }
        let frames = match d.kind.decode(packet, max_frames, pcm) {
            Ok(frames) => frames,
            Err(()) => {
                // A refused packet may have moved the decoder: a chain of its own from here on.
                d.chain = next(chain, b"refused", channels);
                return Err(());
            }
        };
        d.chain = chain;
        let samples = (frames * channels).min(pcm.len());
        let entry = Entry { packet: packet.into(), pcm: pcm[..samples].into(), frames, max_frames };
        let size = entry.packet.len() + samples * 4 + 64;
        let mut kept = KEPT.lock().unwrap_or_else(|e| e.into_inner());
        let k = kept.get_or_insert_with(|| Kept { by_chain: HashMap::new(), order: VecDeque::new(), bytes: 0 });
        if k.by_chain.insert(chain, entry).is_none() {
            k.order.push_back(chain);
            k.bytes += size;
        }
        while k.bytes > budget()
            && let Some(old) = k.order.pop_front()
        {
            if let Some(e) = k.by_chain.remove(&old) {
                k.bytes -= e.packet.len() + e.pcm.len() * 4 + 64;
                N[3].fetch_add(1, Relaxed);
            }
        }
        drop(kept);
        if (N[1].fetch_add(1, Relaxed) + 1).is_multiple_of(4096) {
            say();
        }
        Ok(frames)
    }
}

use super::xasync::E_INVALIDARG;
use super::xgameruntime::{HRESULT, S_OK};
use crate::{HleModule, hle_export};

const E_NOTIMPL: HRESULT = 0x8000_4001_u32 as i32;
const E_OUTOFMEMORY: HRESULT = 0x8007_000E_u32 as i32;
const QUEUE_FULL: HRESULT = 0x8AC8_1000_u32 as i32;
/// No result yet, which titles poll for.
pub(crate) const PENDING_RESULTS: HRESULT = 0x8AC8_1001_u32 as i32;
const INVALID_COMMAND: HRESULT = 0x8AC8_1002_u32 as i32;
const INVALID_STREAM: HRESULT = 0x8AC8_1003_u32 as i32;
const ALREADY_ACTIVE: HRESULT = 0x8AC8_1005_u32 as i32;
const BAD_PACKET: HRESULT = 0x8AC8_1008_u32 as i32;

/// Processing kinds (`XApuProcessType`).
const DECODE_OPUS: u32 = 1;
const DECODE_CONVERT_OPUS: u32 = 2;
const CONVERT_PCM: u32 = 3;

const ACTIVATE: u32 = 1;
const DEACTIVATE: u32 = 2;
const PROCESS: u32 = 3;
const NOTIFY: u32 = 4;
const RESET: u32 = 5;

/// Command options: signal the connection's event when the result is ready;
/// give out converted frames without waiting for a whole output; (with a
/// reset) reset the decoder only.
const SIGNAL: u32 = 1;
const FLUSH: u32 = 2;
const RESET_DECODER: u32 = 4;
/// Connect options.
const DEINTERLEAVED_INPUT: u32 = 2;
const DEINTERLEAVED_OUTPUT: u32 = 4;
const RESULT_EVENT: u32 = 8;

/// The longest Opus packet duration at 48 kHz (120 ms).
const MAX_FRAMES: usize = 5760;

#[repr(C)]
pub struct ConnectInput {
    process: u32,
    streams: u32,
    commands_per_stream: u32,
    memory: u32,
    frames_per_output: u32,
    options: u32,
}

#[repr(C)]
pub struct ConnectOutput {
    memory: *mut c_void,
    result_event: HANDLE,
}

/// What every command starts with, and what its result echoes.
#[repr(C, packed)]
#[derive(Clone, Copy)]
pub struct CommandId {
    kind: u32,
    stream: u32,
    sequence: u32,
    options: u32,
    context: u64,
}

#[repr(C, packed)]
struct Activate {
    id: CommandId,
    channels: u32,
    init_length: u32,
    init: *const c_void,
    start_pitch: f32,
    processing_length: u32,
    processing: *mut c_void,
}

#[repr(C, packed)]
#[derive(Clone, Copy)]
struct Process {
    id: CommandId,
    pitch_ramp: f32,
    target_pitch: f32,
    first_frame: u32,
    frame_count: u32,
    input_length: u32,
    input: *const u8,
    output_length: u32,
    output: *mut u8,
}

#[repr(C, packed)]
#[derive(Clone, Copy)]
pub struct ApuResult {
    id: CommandId,
    state: u32,
    state_data: u64,
    usec: u64,
    error: HRESULT,
    frames: u32,
    output_length: u32,
    output: *mut u8,
    pitch: f32,
    input_length: u32,
    input: *const u8,
}

// SAFETY: the raw pointers are title addresses carried through, never
// dereferenced after the result is made.
unsafe impl Send for ApuResult {}

pub struct Connection {
    memory: *mut u8,
    layout: Layout,
    event: HANDLE,
    options: u32,
    per_stream: u32,
    /// `XApuProcessType`, and the frames of each converted output.
    process: u32,
    chunk: usize,
    state: Mutex<State>,
    done_cv: Condvar,
    /// `LARP_APU_AHEAD=1`: the commands are run off the title's thread ([`ahead`]), in queue order, by whoever
    /// holds `work`.
    ahead: bool,
    work: Mutex<()>,
}

struct State {
    streams: Vec<Option<Arc<Mutex<Stream>>>>,
    /// Results not yet dequeued, per stream (includes in-flight async commands).
    queued: Vec<u32>,
    /// Async `PROCESS` commands currently running or queued on workers, per stream.
    in_flight: Vec<u32>,
    total_in_flight: u32,
    results: VecDeque<ApuResult>,
    commands: u32,
    dequeued: u32,
    /// `LARP_APU_AHEAD=1`: commands queued and not yet run, in order, after `results`; and whether one is being run
    /// now (taken off `pending`, its result not yet in `results`).
    pending: VecDeque<(Cmd, ApuResult)>,
    running: bool,
}

fn lock(c: &Connection) -> std::sync::MutexGuard<'_, State> {
    c.state.lock().unwrap_or_else(|e| e.into_inner())
}

pub extern "system" fn XApuConnect(
    input: *const ConnectInput,
    output: *mut ConnectOutput,
    handle: *mut *mut Connection,
) -> HRESULT {
    if input.is_null() || output.is_null() || handle.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: checked non-null.
    let input = unsafe { &*input };
    if !(1..=500).contains(&input.streams)
        || !(1..=16).contains(&input.commands_per_stream)
        || input.memory == 0
    {
        return E_INVALIDARG;
    }
    // Converted outputs come in one of these sizes; decoding alone has none.
    match (input.process, input.frames_per_output) {
        (DECODE_OPUS, 0) => {}
        (DECODE_CONVERT_OPUS | CONVERT_PCM, 256 | 480 | 512 | 960 | 1024) => {}
        (DECODE_OPUS | DECODE_CONVERT_OPUS | CONVERT_PCM, _) => return E_INVALIDARG,
        (process, _) => {
            tracing::warn!(process, "audio decoder: unknown processing kind");
            return E_NOTIMPL;
        }
    }
    let Ok(layout) = Layout::from_size_align(input.memory as usize, 16) else {
        return E_INVALIDARG;
    };
    // SAFETY: non-zero size.
    let memory = unsafe { std::alloc::alloc_zeroed(layout) };
    if memory.is_null() {
        return E_OUTOFMEMORY;
    }
    let event = if input.options & RESULT_EVENT != 0 {
        // SAFETY: plain auto-reset event, no name.
        let event = unsafe { CreateEventW(std::ptr::null(), 0, 0, std::ptr::null()) };
        if event.is_null() {
            // SAFETY: allocated above with `layout`.
            unsafe { std::alloc::dealloc(memory, layout) };
            return E_OUTOFMEMORY;
        }
        event
    } else {
        std::ptr::null_mut()
    };
    let streams = input.streams as usize;
    tracing::info!(
        streams,
        memory = input.memory,
        options = input.options,
        "audio decoder connected"
    );
    let connection = Box::new(Connection {
        memory,
        layout,
        event,
        options: input.options,
        per_stream: input.commands_per_stream,
        process: input.process,
        chunk: input.frames_per_output as usize,
        state: Mutex::new(State {
            streams: (0..streams).map(|_| None).collect(),
            queued: vec![0; streams],
            in_flight: vec![0; streams],
            total_in_flight: 0,
            results: VecDeque::new(),
            commands: 0,
            dequeued: 0,
            pending: VecDeque::new(),
            running: false,
        }),
        done_cv: Condvar::new(),
        ahead: ahead::on(),
        work: Mutex::new(()),
    });
    if connection.ahead {
        ahead::listed(std::ptr::from_ref(&*connection) as usize, true);
    }
    // SAFETY: checked non-null.
    unsafe {
        output.write(ConnectOutput {
            memory: memory.cast(),
            result_event: event,
        });
        handle.write(Box::into_raw(connection));
    }
    S_OK
}

pub extern "system" fn XApuDisconnect(handle: *mut Connection) -> HRESULT {
    if handle.is_null() {
        return E_INVALIDARG;
    }
    // `LARP_APU_AHEAD=1`: no thread of ours runs its commands from here on.
    ahead::listed(handle as usize, false);
    // Wait for every in-flight async decode job referencing this connection to finish.
    // SAFETY: made by `XApuConnect`; disconnected once.
    {
        let connection = unsafe { &*handle };
        let mut state = lock(connection);
        while state.total_in_flight > 0 {
            state = connection.done_cv.wait(state).unwrap_or_else(|e| e.into_inner());
        }
    }
    // SAFETY: made by `XApuConnect`; disconnected once, and all workers drained above.
    let connection = unsafe { Box::from_raw(handle) };
    // A command its thread runs now ends first.
    drop(connection.work.lock().unwrap_or_else(|e| e.into_inner()));
    if !connection.event.is_null() {
        // SAFETY: our event.
        unsafe { CloseHandle(connection.event) };
    }
    // SAFETY: allocated in `XApuConnect` with this layout.
    unsafe { std::alloc::dealloc(connection.memory, connection.layout) };
    S_OK
}

pub extern "system" fn XApuEnqueueCommand(
    handle: *mut Connection,
    command: *const CommandId,
    total: *mut u32,
) -> HRESULT {
    if handle.is_null() || command.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: a connection from `XApuConnect`; every command starts with an id.
    let (connection, id) = unsafe { (&*handle, command.read_unaligned()) };
    let mut state = lock(connection);
    let stream = id.stream as usize;
    if stream >= state.streams.len() {
        return INVALID_STREAM;
    }
    if state.queued[stream] >= connection.per_stream {
        return QUEUE_FULL;
    }
    // `LARP_APU_AHEAD=1`: queued to run off this thread, in order; whoever dequeues its result first runs it here
    // if no thread of ours has yet.
    if connection.ahead {
        let result = ApuResult {
            id,
            state: 0,
            state_data: 0,
            usec: 0,
            error: S_OK,
            frames: 0,
            output_length: 0,
            output: std::ptr::null_mut(),
            pitch: 1.0,
            input_length: 0,
            input: std::ptr::null(),
        };
        let cmd = match id.kind {
            ACTIVATE => {
                // SAFETY: an activate command is this struct.
                let activate = unsafe { command.cast::<Activate>().read_unaligned() };
                Cmd::Activate(activate.channels, activate.start_pitch)
            }
            DEACTIVATE => Cmd::Deactivate,
            RESET => Cmd::Reset,
            NOTIFY => Cmd::Notify,
            // SAFETY: a process command is this struct.
            PROCESS => Cmd::Process(unsafe { command.cast::<Process>().read_unaligned() }),
            _ => return INVALID_COMMAND,
        };
        state.pending.push_back((cmd, result));
        state.queued[stream] += 1;
        state.commands = state.commands.wrapping_add(1);
        if !total.is_null() {
            // SAFETY: optional out parameter.
            unsafe { total.write(state.commands) };
        }
        drop(state);
        ahead::give(handle as usize);
        if id.options & SIGNAL != 0 && !connection.event.is_null() {
            // SAFETY: our event.
            unsafe { SetEvent(connection.event) };
        }
        return S_OK;
    }
    if id.kind == PROCESS && async_opus_enabled() {
        if let Some(stream_arc) = state.streams[stream].as_ref().map(Arc::clone) {
            // SAFETY: a process command is this struct.
            let process_cmd = unsafe { command.cast::<Process>().read_unaligned() };
            state.queued[stream] += 1;
            state.in_flight[stream] += 1;
            state.total_in_flight += 1;
            state.commands = state.commands.wrapping_add(1);
            let commands = state.commands;
            drop(state);
            if !total.is_null() {
                // SAFETY: optional out parameter.
                unsafe { total.write(commands) };
            }
            let w = &opus_pool()[stream & 1];
            {
                let mut jobs = w.jobs.lock().unwrap_or_else(|e| e.into_inner());
                jobs.push_back(OpusJob {
                    conn: handle as usize,
                    stream_idx: stream,
                    stream: stream_arc,
                    id,
                    command: process_cmd,
                    options: connection.options,
                    process: connection.process,
                    chunk: connection.chunk,
                });
            }
            w.cv.notify_one();
            return S_OK;
        }
    }
    // Preserve strict per-stream FIFO order before synchronous control/process commands.
    while state.in_flight[stream] > 0 {
        state = connection.done_cv.wait(state).unwrap_or_else(|e| e.into_inner());
    }
    let mut result = ApuResult {
        id,
        state: 0,
        state_data: 0,
        usec: 0,
        error: S_OK,
        frames: 0,
        output_length: 0,
        output: std::ptr::null_mut(),
        pitch: 1.0,
        input_length: 0,
        input: std::ptr::null(),
    };
    let state_ref = &mut *state;
    let slot = &mut state_ref.streams[stream];
    match id.kind {
        ACTIVATE => {
            // SAFETY: an activate command is this struct.
            let activate = unsafe { command.cast::<Activate>().read_unaligned() };
            let (channels, start_pitch) = (activate.channels, activate.start_pitch);
            tracing::debug!(stream, channels, process = connection.process, "audio stream activated");
            result.error = if slot.is_some() {
                ALREADY_ACTIVE
            } else {
                match Stream::new(connection.process, channels, start_pitch) {
                    Some(s) => {
                        *slot = Some(Arc::new(Mutex::new(s)));
                        S_OK
                    }
                    None => {
                        tracing::warn!(stream, channels, process = connection.process, "audio decoder: a stream of these channels is not taken");
                        E_INVALIDARG
                    }
                }
            };
        }
        DEACTIVATE => {
            *slot = None;
            #[cfg(feature = "diagnostics")]
            opus_log(handle, stream, None);
        }
        RESET => {
            if let Some(s) = slot {
                s.lock().unwrap_or_else(|e| e.into_inner()).reset(id.options & RESET_DECODER != 0);
            }
        }
        NOTIFY => {}
        PROCESS => {
            // SAFETY: a process command is this struct.
            let command = unsafe { command.cast::<Process>().read_unaligned() };
            match slot {
                Some(s) => {
                    let mut s = s.lock().unwrap_or_else(|e| e.into_inner());
                    match &mut *s {
                        Stream { decoder: Some(d), converter: None, pcm } => {
                            // `LARP_YIELD=1`, off by default: the packet decoded at below-normal priority.
                            larp_gpu::background_section(|| process(d, pcm, connection.options, &command, &mut result));
                        }
                        s => s.convert(connection.options, connection.chunk, &command, &mut result),
                    }
                }
                None => result.error = INVALID_STREAM,
            }
            #[cfg(feature = "diagnostics")]
            opus_log(handle, stream, Some(result.frames));
        }
        _ => return INVALID_COMMAND,
    }
    report(&id, connection.process, &result);
    state.queued[stream] += 1;
    state.commands = state.commands.wrapping_add(1);
    state.results.push_back(result);
    if !total.is_null() {
        // SAFETY: optional out parameter.
        unsafe { total.write(state.commands) };
    }
    if id.options & SIGNAL != 0 && !connection.event.is_null() {
        // SAFETY: our event.
        unsafe { SetEvent(connection.event) };
    }
    S_OK
}

/// The first commands of each outcome are logged (music silent while voices and
/// effects play, with nothing in the log): the first packet decoded, and the first 16 refused
/// with what they were.
fn report(id: &CommandId, process: u32, result: &ApuResult) {
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    static DECODED: AtomicBool = AtomicBool::new(false);
    static REFUSED: AtomicU32 = AtomicU32::new(0);
    let (kind, stream, error) = (id.kind, id.stream, result.error);
    let (frames, bytes, input) = (result.frames, result.input_length, result.input);
    if error == S_OK {
        if kind == PROCESS && frames > 0 && !DECODED.swap(true, Ordering::Relaxed) {
            tracing::info!(process, frames, bytes, "audio decoder: first packet decoded");
        }
        return;
    }
    if REFUSED.fetch_add(1, Ordering::Relaxed) >= 16 {
        return;
    }
    let head: Vec<u8> = if input.is_null() || bytes == 0 {
        Vec::new()
    } else {
        // SAFETY: the title's input in its connection memory, as decoded above.
        unsafe { std::slice::from_raw_parts(input, (bytes as usize).min(8)) }.to_vec()
    };
    tracing::warn!(
        kind,
        stream,
        process,
        error = format_args!("{error:#x}"),
        bytes,
        head = format_args!("{head:02x?}"),
        "audio decoder: command refused (the first 16 are logged)"
    );
}

/// An active stream: its Opus decoder (decoding kinds), its converter
/// (converting kinds), and a reusable PCM scratch buffer (avoids a 46 KiB
/// heap allocation + zeroing on every packet).
struct Stream {
    decoder: Option<OpusDecoder>,
    converter: Option<Converter>,
    pcm: Vec<f32>,
}

impl Stream {
    fn new(process: u32, channels: u32, start_pitch: f32) -> Option<Stream> {
        if !(1..=2).contains(&channels) {
            return None;
        }
        let channels = channels as usize;
        let decoder = match process {
            CONVERT_PCM => None,
            _ => Some(OpusDecoder::new(48_000, channels).ok()?),
        };
        let pcm = if decoder.is_some() { vec![0f32; MAX_FRAMES * channels] } else { Vec::new() };
        let converter = (process != DECODE_OPUS).then(|| Converter::new(channels, start_pitch));
        Some(Stream { decoder, converter, pcm })
    }

    /// Back to as activated: the decoder and the converter, or with
    /// `XApuCommandOptions::Decoder` the decoder only.
    fn reset(&mut self, decoder_only: bool) {
        if let Some(d) = &mut self.decoder {
            let _ = d.reset_state();
        }
        if let Some(c) = &mut self.converter
            && !decoder_only
        {
            c.reset();
        }
    }

    /// One command of a converting kind: its frames (an Opus packet decoded,
    /// from `first_frame` on and at most `frame_count`, or the title's float
    /// PCM) go into the converter, and a whole output of converted frames
    /// comes out once there is one (all there is, with `Flush`).
    fn convert(&mut self, options: u32, chunk: usize, command: &Process, result: &mut ApuResult) {
        let Some(converter) = &mut self.converter else {
            result.error = INVALID_STREAM;
            return;
        };
        let channels = converter.channels;
        let (input, input_length) = (command.input, command.input_length);
        let (output, output_length) = (command.output, command.output_length);
        (result.input, result.input_length, result.output) = (input, input_length, output);
        if output.is_null() || (input_length > 0 && input.is_null()) {
            result.error = E_INVALIDARG;
            return;
        }
        if input_length > 0 {
            // SAFETY: the title's input in its connection memory.
            let bytes = unsafe { std::slice::from_raw_parts(input, input_length as usize) };
            match &mut self.decoder {
                Some(decoder) => {
                    let Some(kept) = decode_into_scratch(
                        decoder,
                        bytes,
                        &mut self.pcm,
                        command.first_frame,
                        command.frame_count as usize,
                    ) else {
                        result.error = BAD_PACKET;
                        return;
                    };
                    converter.input.extend_from_slice(kept);
                }
                None => {
                    let chunks = bytes.as_chunks::<4>().0;
                    let count = chunks.len() / channels;
                    converter.input.reserve(count * channels);
                    if options & DEINTERLEAVED_INPUT != 0 && channels == 2 {
                        for i in 0..count {
                            converter.input.push(f32::from_le_bytes(chunks[i]));
                            converter.input.push(f32::from_le_bytes(chunks[count + i]));
                        }
                    } else {
                        converter.input.extend(chunks[..count * channels].iter().map(|b| f32::from_le_bytes(*b)));
                    }
                }
            }
        }
        let total_input_frames = converter.input_frames();
        let used = converter.run(command.target_pitch, command.pitch_ramp);
        let used_here = used.min(total_input_frames);

        let deinterleaved = options & DEINTERLEAVED_OUTPUT != 0 && channels == 2;
        let ready = converter.output.len() / channels;
        let flush = command.id.options & FLUSH != 0;
        let mut give = if ready >= chunk { chunk } else if flush { ready } else { 0 };
        // Room: a deinterleaved output has its second channel at `chunk`.
        let room = output_length as usize / 4;
        give = give.min(if deinterleaved { room.saturating_sub(chunk).min(chunk) } else { room / channels });
        // SAFETY: inside the title's output buffer of `output_length` bytes
        // (checked against `room` above), written as bytes: it need not be
        // aligned.
        let write = |at: usize, v: f32| unsafe { output.add(at * 4).cast::<[u8; 4]>().write_unaligned(v.to_le_bytes()) };
        if deinterleaved {
            let mut out = converter.output.drain(..give * 2);
            for i in 0..give {
                if let (Some(l), Some(r)) = (out.next(), out.next()) {
                    write(i, l);
                    write(chunk + i, r);
                }
            }
        } else {
            for (i, sample) in converter.output.drain(..give * channels).enumerate() {
                write(i, sample);
            }
        }
        let left = converter.output.len() / channels;
        result.frames = give as u32;
        result.output_length = match (give, deinterleaved) {
            (0, _) => 0,
            (_, true) => ((chunk + give) * 4) as u32,
            _ => (give * channels * 4) as u32,
        };
        result.pitch = converter.pitch;
        result.state = (u32::from(give > 0) * OUTPUT_READY)
            | if left >= chunk { MORE_OUTPUT_AVAILABLE } else { NEED_MORE_INPUT };
        // As u16s: converted frames kept, input frames converted by this
        // command, an internal value, input frames kept unconverted.
        let kept = converter.input_frames() as u64;
        result.state_data = (left as u64).min(0xffff) | (used_here as u64).min(0xffff) << 16 | kept.min(0xffff) << 48;
    }
}

/// `XApuStateOptions`.
const OUTPUT_READY: u32 = 1;
const NEED_MORE_INPUT: u32 = 2;
const MORE_OUTPUT_AVAILABLE: u32 = 4;

/// The pitches the converter takes (1/8 to 8/1).
const PITCHES: std::ops::RangeInclusive<f32> = 0.125..=8.0;

/// A stream's sample-rate converter: `pitch` input frames per output frame,
/// read between neighbouring input frames (linear), the pitch moving toward
/// each command's target by its ramp rate per output frame.
struct Converter {
    channels: usize,
    start_pitch: f32,
    pitch: f32,
    /// Input frames not used up yet (interleaved, starting at `input_head`),
    /// and where in them the next output frame is read.
    input: Vec<f32>,
    input_head: usize,
    pos: f64,
    /// Converted frames not given out yet (interleaved).
    output: VecDeque<f32>,
}

impl Converter {
    fn new(channels: usize, start_pitch: f32) -> Converter {
        let start_pitch = if start_pitch.is_finite() { start_pitch.clamp(*PITCHES.start(), *PITCHES.end()) } else { 1.0 };
        Converter {
            channels,
            start_pitch,
            pitch: start_pitch,
            input: Vec::new(),
            input_head: 0,
            pos: 0.0,
            output: VecDeque::new(),
        }
    }

    fn reset(&mut self) {
        self.pitch = self.start_pitch;
        self.input.clear();
        self.input_head = 0;
        self.pos = 0.0;
        self.output.clear();
    }

    fn input_frames(&self) -> usize {
        (self.input.len() - self.input_head) / self.channels
    }

    /// Converts as far as the input reaches (an output frame needs the
    /// input frame after its position); the input frames used up.
    // shortcut: linear interpolation, not the hardware's filter.
    fn run(&mut self, target: f32, ramp: f32) -> usize {
        let channels = self.channels;
        let active = &self.input[self.input_head..];
        let frames = active.len() / channels;
        let target = if target.is_finite() { target.clamp(*PITCHES.start(), *PITCHES.end()) } else { self.pitch };
        let ramp = ramp.abs();
        while (self.pos as usize) + 1 < frames {
            let i = self.pos as usize;
            let t = (self.pos - i as f64) as f32;
            for c in 0..channels {
                let (a, b) = (active[i * channels + c], active[(i + 1) * channels + c]);
                self.output.push_back(a + (b - a) * t);
            }
            self.pos += f64::from(self.pitch);
            // No ramp: straight to the target.
            self.pitch = if ramp == 0.0 {
                target
            } else if self.pitch < target {
                (self.pitch + ramp).min(target)
            } else {
                (self.pitch - ramp).max(target)
            };
        }
        let used = (self.pos as usize).min(frames);
        self.input_head += used * channels;
        self.pos -= used as f64;
        self.compact_input();
        used
    }

    /// Reclaims consumed prefix without shifting on every command: clears
    /// immediately when empty, or compacts once at least half of `input` has
    /// been consumed.
    fn compact_input(&mut self) {
        if self.input_head == 0 {
            return;
        }
        let remaining = self.input.len() - self.input_head;
        if remaining == 0 {
            self.input.clear();
            self.input_head = 0;
        } else if self.input_head * 2 >= self.input.len() {
            self.input.copy_within(self.input_head.., 0);
            self.input.truncate(remaining);
            self.input_head = 0;
        }
    }
}

/// `LARP_VOICE_LOG=<ms>`: every `ms`, a line per active stream with the
/// frames decoded for it since it was activated (`None`: deactivated).
#[cfg(feature = "diagnostics")]
fn opus_log(connection: *const Connection, stream: usize, frames: Option<u32>) {
    use std::collections::BTreeMap;
    use std::time::Instant;
    type Log = (Option<Instant>, BTreeMap<(usize, usize), u64>);
    static LOG: Mutex<Log> = Mutex::new((None, BTreeMap::new()));
    let Some(ms) = super::audio::voice_log_ms() else {
        return;
    };
    let mut log = LOG.lock().unwrap_or_else(|e| e.into_inner());
    let key = (connection as usize, stream);
    let Some(frames) = frames else {
        log.1.remove(&key);
        return;
    };
    *log.1.entry(key).or_default() += u64::from(frames);
    if log.0.is_some_and(|t| t.elapsed().as_millis() < ms) {
        return;
    }
    log.0 = Some(Instant::now());
    for (&(connection, stream), &frames) in &log.1 {
        tracing::info!(
            connection = format_args!("{connection:#x}"),
            stream,
            frames,
            "Opus stream position"
        );
    }
}

/// Decodes one Opus packet into `pcm`, returning the requested frame slice
/// (`first_frame..`, at most `max_frames` frames), or `None` on a bad packet.
fn decode_into_scratch<'a>(
    decoder: &mut OpusDecoder,
    packet: &[u8],
    pcm: &'a mut Vec<f32>,
    first_frame: u32,
    max_frames: usize,
) -> Option<&'a [f32]> {
    let channels = decoder.channels();
    let needed = MAX_FRAMES * channels;
    if pcm.len() < needed {
        pcm.resize(needed, 0.0);
    }
    let decoded = decoder.decode(packet, MAX_FRAMES, &mut pcm[..needed]).ok()?;
    let first = (first_frame as usize).min(decoded);
    let count = (decoded - first).min(max_frames);
    Some(&pcm[first * channels..(first + count) * channels])
}

/// Decodes one packet into the command's output buffer, keeping the frames
/// from `first_frame` on, at most `frame_count` of them.
fn process(
    decoder: &mut OpusDecoder,
    pcm: &mut Vec<f32>,
    options: u32,
    command: &Process,
    result: &mut ApuResult,
) {
    let channels = decoder.channels();
    let (input, input_length) = (command.input, command.input_length);
    let (output, output_length) = (command.output, command.output_length);
    result.input = input;
    result.input_length = input_length;
    result.output = output;
    if input.is_null() || output.is_null() || input_length == 0 {
        result.error = E_INVALIDARG;
        return;
    }
    // SAFETY: the title's packet in its connection memory.
    let packet = unsafe { std::slice::from_raw_parts(input, input_length as usize) };
    let max_frames = (command.frame_count as usize).min(output_length as usize / (4 * channels));
    let Some(kept) = decode_into_scratch(decoder, packet, pcm, command.first_frame, max_frames) else {
        result.error = BAD_PACKET;
        return;
    };
    let frames = kept.len() / channels;
    let bytes = kept.len() * 4;
    if bytes > 0 {
        // SAFETY: `output` is non-null and holds at least `bytes <= output_length` bytes;
        // writing raw bytes avoids requiring 4-byte alignment on the title's `*mut u8`.
        let out = unsafe { std::slice::from_raw_parts_mut(output, bytes) };
        if options & DEINTERLEAVED_OUTPUT != 0 && channels == 2 {
            let (left, right) = out.split_at_mut(frames * 4);
            let (left, _) = left.as_chunks_mut::<4>();
            let (right, _) = right.as_chunks_mut::<4>();
            for (i, frame) in kept.as_chunks::<2>().0.iter().enumerate() {
                left[i] = frame[0].to_le_bytes();
                right[i] = frame[1].to_le_bytes();
            }
        } else {
            for (dst, &sample) in out.as_chunks_mut::<4>().0.iter_mut().zip(kept) {
                *dst = sample.to_le_bytes();
            }
        }
    }
    result.frames = frames as u32;
    result.output_length = bytes as u32;
}

pub extern "system" fn XApuDequeueResult(handle: *mut Connection, out: *mut ApuResult) -> HRESULT {
    if handle.is_null() || out.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: a connection from `XApuConnect`.
    let connection = unsafe { &*handle };
    let mut state = lock(connection);
    // `LARP_APU_AHEAD=1`: the next result's command not run yet: run here (and what is before it).
    if connection.ahead && state.results.is_empty() && (state.running || !state.pending.is_empty()) && helper_fast() {
        // `LARP_AUDIO_HELPER=fast`: the helper lets the `work` lock go after each command; while it holds it, the
        // command it runs is the next result (queue order), so this waits for that result alone.
        drop(state);
        loop {
            if !lock(connection).results.is_empty() {
                break;
            }
            let work = match connection.work.try_lock() {
                Ok(g) => Some(g),
                Err(std::sync::TryLockError::Poisoned(p)) => Some(p.into_inner()),
                Err(std::sync::TryLockError::WouldBlock) => None,
            };
            if let Some(_work) = work {
                if lock(connection).results.is_empty() {
                    ahead::run_next(connection, false);
                }
                break;
            }
            std::thread::yield_now();
        }
        state = lock(connection);
    } else if connection.ahead && state.results.is_empty() && (state.running || !state.pending.is_empty()) {
        let running = state.running;
        drop(state);
        // (The thread runs the next command now: raised while this waits for it.)
        if running {
            ahead::waited(true);
        }
        let work = connection.work.lock().unwrap_or_else(|e| e.into_inner());
        if running {
            ahead::waited(false);
        }
        if lock(connection).results.is_empty() {
            ahead::run_next(connection, false);
        }
        drop(work);
        state = lock(connection);
    }
    let Some(result) = state.results.pop_front() else {
        return PENDING_RESULTS;
    };
    let stream = result.id.stream as usize;
    state.queued[stream] -= 1;
    state.dequeued = state.dequeued.wrapping_add(1);
    // SAFETY: the title passes room for one result.
    unsafe { out.write_unaligned(result) };
    S_OK
}

pub extern "system" fn XApuGetResultCount(handle: *mut Connection, total: *mut u32) -> u32 {
    if handle.is_null() {
        return 0;
    }
    // SAFETY: a connection from `XApuConnect`.
    let state = lock(unsafe { &*handle });
    if !total.is_null() {
        // SAFETY: optional out parameter.
        unsafe { total.write(state.dequeued) };
    }
    // `LARP_APU_AHEAD=1`: a queued command's result is there for the dequeue, which runs it if need be.
    if !state.pending.is_empty() || state.running {
        return (state.results.len() + state.pending.len() + usize::from(state.running)) as u32;
    }
    state.results.len() as u32
}

/// `LARP_AUDIO_HELPER=fast` (off by default): the layer's audio helper threads (`LARP_APU_AHEAD`'s Opus decodes,
/// `LARP_DSP_AHEAD`'s reverb in `super::dsp_hooks`) run as Windows' multimedia scheduler's "Pro Audio" task (above
/// normal, not the slow class preferred) instead of below normal on the slow class, and the Opus helper lets each
/// connection's lock go after every command. The title's mixer waits on them; at below normal on a busy processor
/// they were not run in time (some 50 waits a second) and the sound crackled. The same work.
pub(crate) fn helper_fast() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var("LARP_AUDIO_HELPER").is_ok_and(|v| v.trim() == "fast");
        if on {
            tracing::info!(
                "audio: the layer's audio helper threads run as \"Pro Audio\" (multimedia scheduler), on any processor, \
                 one command at a time (LARP_AUDIO_HELPER=fast)"
            );
        }
        on
    })
}

/// Sets up the calling thread as an audio helper under `LARP_AUDIO_HELPER=fast`: the multimedia scheduler's
/// "Pro Audio" task, or the highest normal priority if that is refused.
pub(crate) fn helper_thread() {
    #[link(name = "avrt")]
    unsafe extern "system" {
        fn AvSetMmThreadCharacteristicsW(task: *const u16, index: *mut u32) -> HANDLE;
    }
    let task: Vec<u16> = "Pro Audio\0".encode_utf16().collect();
    let mut index = 0u32;
    // SAFETY: a nul-terminated task name and an output index.
    let h = unsafe { AvSetMmThreadCharacteristicsW(task.as_ptr(), &mut index) };
    if h.is_null() {
        // SAFETY: this thread's pseudo handle and a documented priority (highest).
        unsafe {
            windows_sys::Win32::System::Threading::SetThreadPriority(
                windows_sys::Win32::System::Threading::GetCurrentThread(),
                2,
            )
        };
        tracing::warn!("audio helper: the multimedia scheduler refused \"Pro Audio\"; highest priority instead");
    }
    // `larp_gpu::audio_helper_place` here, `LARP_AUDIO_PLACE`; thread placement.
}

/// `LARP_APU_AHEAD=1`: a command as queued, to run later in queue order.
#[derive(Clone, Copy)]
enum Cmd {
    /// Channels and start pitch.
    Activate(u32, f32),
    Deactivate,
    Reset,
    Notify,
    Process(Process),
}

/// `LARP_APU_AHEAD=1`, off by default: the title's audio commands (the Opus decodes, a few ms
/// a frame inside `XApuEnqueueCommand` on the title's busiest worker) are run after the enqueue by a thread of ours
/// at below-normal priority, in queue order per connection; the dequeue that finds its result not run yet runs it on
/// the title's thread as before. The title keeps the input and output memory of a command until it has dequeued its
/// result (the console's decoder runs commands after the enqueue too), so the order of results and what they hold are
/// as before. In place of the async Opus pool (`LARP_ASYNC_OPUS`) when set; each command is run by the
/// layer's own stream code (decode, convert), as its synchronous path runs it.
mod ahead {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

    pub(super) fn on() -> bool {
        static ON: OnceLock<bool> = OnceLock::new();
        *ON.get_or_init(|| {
            let on = std::env::var("LARP_APU_AHEAD").is_ok_and(|v| v.trim() == "1");
            if on {
                tracing::info!(
                    "audio decoder: commands run after the enqueue on a thread of the layer's, below normal priority; a \
                     dequeue that finds one not run runs it (LARP_APU_AHEAD=1, alternative path)"
                );
            }
            on
        })
    }

    /// Live connections (their addresses) and the line to the thread.
    static LIVE: Mutex<Vec<usize>> = Mutex::new(Vec::new());
    static LINE: OnceLock<std::sync::mpsc::Sender<usize>> = OnceLock::new();
    /// Commands run by the thread, by a dequeue (the title's thread), and the thread's nanoseconds; and dequeues
    /// that waited for the thread (it raised meanwhile).
    static RUN: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
    /// The thread's handle (to raise it while a dequeue waits for it).
    static WORKER: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

    /// A dequeue waits for the command the thread runs: it runs as chain work meanwhile (`up`), then back.
    pub(super) fn waited(up: bool) {
        let h = WORKER.load(Relaxed);
        if h != 0 && up {
            RUN[3].fetch_add(1, Relaxed);
        }
        // `larp_gpu::DEMAND_RAISED[2]` counted and `larp_gpu::waited_thread(h, up, true)` here: the thread raised
        // to the title's top worker level while waited for; thread placement.
    }

    pub(super) fn listed(connection: usize, live: bool) {
        let mut l = LIVE.lock().unwrap_or_else(|e| e.into_inner());
        if live {
            l.push(connection);
        } else {
            l.retain(|&c| c != connection);
        }
    }

    /// A command of `connection` was queued: the thread runs what it has queued.
    pub(super) fn give(connection: usize) {
        let line = LINE.get_or_init(|| {
            let (tx, rx) = std::sync::mpsc::channel::<usize>();
            let _ = std::thread::Builder::new().name("larp-apu-ahead".into()).spawn(move || {
                if super::helper_fast() {
                    super::helper_thread();
                    // `LARP_AUDIO_HELPER=fast`: one command at a time, the connection's `work` lock let go after
                    // each, so a dequeue waiting for its result waits for one decode, not the batch.
                    while let Ok(c) = rx.recv() {
                        let began = std::time::Instant::now();
                        loop {
                            let live = LIVE.lock().unwrap_or_else(|e| e.into_inner());
                            if !live.contains(&c) {
                                break;
                            }
                            // SAFETY: as below: a live connection, its `work` lock taken before `LIVE` is let go,
                            // taken again (and `LIVE` checked again) for each command.
                            let connection = unsafe { &*(c as *const Connection) };
                            let work = connection.work.lock().unwrap_or_else(|e| e.into_inner());
                            drop(live);
                            let more = run_next(connection, true);
                            drop(work);
                            if !more {
                                break;
                            }
                        }
                        RUN[2].fetch_add(began.elapsed().as_nanos() as u64, Relaxed);
                    }
                    return;
                }
                // `larp_gpu::background_thread` here, its placement.
                #[link(name = "kernel32")]
                unsafe extern "system" {
                    fn OpenThread(access: u32, inherit: i32, id: u32) -> isize;
                    fn GetCurrentThreadId() -> u32;
                }
                // THREAD_SET_INFORMATION | THREAD_QUERY_INFORMATION: raised while a dequeue waits for it.
                // SAFETY: plain calls.
                WORKER.store(unsafe { OpenThread(0x0060, 0, GetCurrentThreadId()) } as usize, Relaxed);
                // SAFETY: this thread's pseudo handle and a documented priority (below normal).
                unsafe {
                    windows_sys::Win32::System::Threading::SetThreadPriority(
                        windows_sys::Win32::System::Threading::GetCurrentThread(),
                        -1,
                    )
                };
                while let Ok(c) = rx.recv() {
                    let live = LIVE.lock().unwrap_or_else(|e| e.into_inner());
                    if !live.contains(&c) {
                        continue;
                    }
                    // SAFETY: a live connection: its disconnect takes it off `LIVE` and then waits for its `work`
                    // lock, which is taken here before `LIVE` is let go.
                    let connection = unsafe { &*(c as *const Connection) };
                    let work = connection.work.lock().unwrap_or_else(|e| e.into_inner());
                    drop(live);
                    let began = std::time::Instant::now();
                    while run_next(connection, true) {}
                    drop(work);
                    RUN[2].fetch_add(began.elapsed().as_nanos() as u64, Relaxed);
                }
            });
            tx
        });
        let _ = line.send(connection);
    }

    /// Runs the first command of `c` not run yet (the caller holds the connection's `work` lock); false if none
    /// was waiting. The command is run by the layer's stream code, as its synchronous path runs it.
    pub(super) fn run_next(c: &Connection, worker: bool) -> bool {
        let Some((cmd, mut result)) = ({
            let mut st = lock(c);
            let next = st.pending.pop_front();
            st.running = next.is_some();
            next
        }) else {
            return false;
        };
        let id = result.id;
        let stream = id.stream as usize;
        match cmd {
            Cmd::Activate(channels, start_pitch) => {
                let mut st = lock(c);
                if let Some(slot) = st.streams.get_mut(stream) {
                    tracing::debug!(stream, channels, process = c.process, "audio stream activated");
                    result.error = if slot.is_some() {
                        ALREADY_ACTIVE
                    } else {
                        match Stream::new(c.process, channels, start_pitch) {
                            Some(s) => {
                                *slot = Some(Arc::new(Mutex::new(s)));
                                S_OK
                            }
                            None => {
                                tracing::warn!(stream, channels, process = c.process, "audio decoder: a stream of these channels is not taken");
                                E_INVALIDARG
                            }
                        }
                    };
                }
            }
            Cmd::Deactivate => {
                if let Some(slot) = lock(c).streams.get_mut(stream) {
                    *slot = None;
                }
            }
            Cmd::Reset => {
                let s = lock(c).streams.get(stream).and_then(|s| s.as_ref().map(Arc::clone));
                if let Some(s) = s {
                    s.lock().unwrap_or_else(|e| e.into_inner()).reset(id.options & RESET_DECODER != 0);
                }
            }
            Cmd::Notify => {}
            Cmd::Process(command) => {
                let s = lock(c).streams.get(stream).and_then(|s| s.as_ref().map(Arc::clone));
                match s {
                    Some(s) => {
                        let mut s = s.lock().unwrap_or_else(|e| e.into_inner());
                        match &mut *s {
                            Stream { decoder: Some(d), converter: None, pcm } => {
                                process(d, pcm, c.options, &command, &mut result);
                            }
                            s => s.convert(c.options, c.chunk, &command, &mut result),
                        }
                    }
                    None => result.error = INVALID_STREAM,
                }
            }
        }
        report(&id, c.process, &result);
        RUN[usize::from(!worker)].fetch_add(1, Relaxed);
        let mut st = lock(c);
        st.results.push_back(result);
        st.running = false;
        true
    }
}

pub(crate) fn module() -> HleModule {
    HleModule {
        name: "apu",
        dlls: &["xapu.dll"],
        exports: vec![
            hle_export!(XApuConnect),
            hle_export!(XApuDisconnect),
            hle_export!(XApuEnqueueCommand),
            hle_export!(XApuDequeueResult),
            hle_export!(XApuGetResultCount),
        ],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use opus_pure::{Application, OpusEncoder};

    fn id(kind: u32, stream: u32) -> CommandId {
        CommandId {
            kind,
            stream,
            sequence: 7,
            options: 0,
            context: 0x1234,
        }
    }

    #[test]
    fn the_converter_follows_its_pitch() {
        // Pitch 1: the input as it is (behind by the one frame it needs).
        let mut c = Converter::new(1, 1.0);
        c.input.extend((0..100).map(|i| i as f32));
        assert_eq!(c.run(1.0, 0.0), 99);
        assert_eq!(c.output.iter().copied().collect::<Vec<_>>(), (0..99).map(|i| i as f32).collect::<Vec<_>>());
        // Pitch 2: every other frame; half as many.
        let mut c = Converter::new(2, 2.0);
        c.input.extend((0..200).flat_map(|i| [i as f32, -(i as f32)]));
        c.run(2.0, 0.0);
        assert_eq!(c.output.len() / 2, 100);
        assert_eq!((c.output[2], c.output[3]), (2.0, -2.0));
        // Pitch 0.5: between frames, twice as many.
        let mut c = Converter::new(1, 0.5);
        c.input.extend([0.0, 1.0, 2.0]);
        c.run(0.5, 0.0);
        assert_eq!(c.output.iter().copied().collect::<Vec<_>>(), [0.0, 0.5, 1.0, 1.5]);
        // A ramp moves the pitch by its rate per output frame, up to the target.
        let mut c = Converter::new(1, 1.0);
        c.input.extend(std::iter::repeat_n(0.0, 50));
        c.run(1.5, 0.01);
        assert!((c.pitch - 1.4).abs() < 0.02 || c.pitch == 1.5, "{}", c.pitch);
        c.input.extend(std::iter::repeat_n(0.0, 500));
        c.run(1.5, 0.01);
        assert_eq!(c.pitch, 1.5);
        // Pitches outside 1/8 to 8 are taken to the nearest.
        assert_eq!(Converter::new(1, 20.0).pitch, 8.0);
    }

    fn connect(process: u32, chunk: u32, options: u32) -> (*mut Connection, *mut u8) {
        let input = ConnectInput { process, streams: 2, commands_per_stream: 4, memory: 0x4_0000, frames_per_output: chunk, options };
        let mut output = ConnectOutput { memory: std::ptr::null_mut(), result_event: std::ptr::null_mut() };
        let mut handle = std::ptr::null_mut();
        assert_eq!(XApuConnect(&input, &mut output, &mut handle), S_OK);
        (handle, output.memory.cast())
    }

    fn run(handle: *mut Connection, command: *const CommandId) -> ApuResult {
        assert_eq!(XApuEnqueueCommand(handle, command, std::ptr::null_mut()), S_OK);
        let mut result = std::mem::MaybeUninit::<ApuResult>::zeroed();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            let hr = XApuDequeueResult(handle, result.as_mut_ptr());
            if hr == S_OK {
                break;
            }
            assert_eq!(hr, PENDING_RESULTS);
            assert!(std::time::Instant::now() < deadline, "async Opus result timed out");
            std::thread::yield_now();
        }
        // SAFETY: written above.
        unsafe { result.assume_init() }
    }

    fn activate(stream: u32, channels: u32, pitch: f32) -> Activate {
        Activate {
            id: id(ACTIVATE, stream),
            channels,
            init_length: 0,
            init: std::ptr::null(),
            start_pitch: pitch,
            processing_length: 0,
            processing: std::ptr::null_mut(),
        }
    }

    /// Float PCM converted at pitch 1 comes out in whole outputs of the
    /// connection's size, the rest kept; `Flush` gives out what there is.
    #[test]
    fn pcm_converts_in_whole_outputs() {
        // A converting kind needs an output size; decoding alone has none.
        let bad = ConnectInput { process: CONVERT_PCM, streams: 1, commands_per_stream: 1, memory: 0x1000, frames_per_output: 300, options: 0 };
        let mut out = ConnectOutput { memory: std::ptr::null_mut(), result_event: std::ptr::null_mut() };
        let mut h = std::ptr::null_mut();
        assert_eq!(XApuConnect(&bad, &mut out, &mut h), E_INVALIDARG);

        for deinterleaved in [false, true] {
            let options = if deinterleaved { DEINTERLEAVED_OUTPUT } else { 0 };
            let (handle, base) = connect(CONVERT_PCM, 256, options);
            let start = activate(0, 2, 1.0);
            let error = run(handle, (&raw const start).cast()).error;
            assert_eq!(error, S_OK);
            // 200 stereo frames: left counts up, right down.
            let frames = 200usize;
            let samples: Vec<f32> = (0..frames).flat_map(|i| [i as f32, -(i as f32)]).collect();
            // SAFETY: inside the connection memory.
            unsafe { std::ptr::copy_nonoverlapping(samples.as_ptr().cast::<u8>(), base, samples.len() * 4) };
            let mut command = Process {
                id: id(PROCESS, 0),
                pitch_ramp: 0.0,
                target_pitch: 1.0,
                first_frame: 0,
                frame_count: frames as u32,
                input_length: (samples.len() * 4) as u32,
                input: base,
                output_length: 256 * 2 * 4,
                output: base.wrapping_add(0x1_0000),
            };
            // 199 converted: less than an output, kept.
            let first = run(handle, (&raw const command).cast());
            let (error, given, state, data) = (first.error, first.frames, first.state, first.state_data);
            assert_eq!((error, given, state & NEED_MORE_INPUT), (S_OK, 0, NEED_MORE_INPUT));
            assert_eq!(data & 0xffff, 199, "converted and kept");
            // 399 converted: one output of 256 frames, 143 kept.
            let second = run(handle, (&raw const command).cast());
            let (given, state, data) = (second.frames, second.state, second.state_data);
            assert_eq!((given, state & OUTPUT_READY), (256, OUTPUT_READY));
            assert_eq!(data & 0xffff, 143);
            // SAFETY: the output just written.
            let pcm = unsafe { std::slice::from_raw_parts(base.wrapping_add(0x1_0000).cast::<f32>(), 512) };
            let frame = |i: usize| if deinterleaved { (pcm[i], pcm[256 + i]) } else { (pcm[2 * i], pcm[2 * i + 1]) };
            for i in [0, 1, 199, 200, 255] {
                assert_eq!(frame(i), ((i % 200) as f32, -((i % 200) as f32)), "frame {i}");
            }
            // Flush: the 143 kept (and what this command adds) at once.
            command.id.options = FLUSH;
            command.input_length = 0;
            let flushed = run(handle, (&raw const command).cast());
            let given = flushed.frames;
            assert_eq!(given, 143);
            assert_eq!(XApuDisconnect(handle), S_OK);
        }
    }

    /// Opus decoded and converted at pitch 2: half the frames, in outputs.
    #[test]
    fn decoded_opus_converts_at_its_pitch() {
        let tone: Vec<f32> = (0..960).map(|i| (i as f32 * 440.0 * std::f32::consts::TAU / 48_000.0).sin() * 0.5).collect();
        let mut encoder = OpusEncoder::new(48_000, 1, Application::Audio).unwrap();
        let mut packet = [0u8; 1500];
        let n = encoder.encode(&tone, 960, &mut packet).unwrap();
        let (handle, base) = connect(DECODE_CONVERT_OPUS, 480, 0);
        let start = activate(1, 1, 2.0);
        let error = run(handle, (&raw const start).cast()).error;
        assert_eq!(error, S_OK);
        // SAFETY: inside the connection memory.
        unsafe { std::ptr::copy_nonoverlapping(packet.as_ptr(), base, n) };
        let command = Process {
            id: id(PROCESS, 1),
            pitch_ramp: 0.0,
            target_pitch: 2.0,
            first_frame: 0,
            frame_count: u32::MAX,
            input_length: n as u32,
            input: base,
            output_length: 480 * 4,
            output: base.wrapping_add(0x1_0000),
        };
        // 960 frames at pitch 2: 480 out, one whole output.
        let result = run(handle, (&raw const command).cast());
        let (error, frames, pitch) = (result.error, result.frames, result.pitch);
        assert_eq!((error, frames, pitch), (S_OK, 480, 2.0));
        assert_eq!(XApuDisconnect(handle), S_OK);
    }

    #[test]
    fn decodes_opus_as_the_title_drives_it() {
        assert_eq!(size_of::<ApuResult>(), 0x50);
        // 256 mono/stereo streams, two commands each, as the title connects.
        let input = ConnectInput {
            process: DECODE_OPUS,
            streams: 256,
            commands_per_stream: 2,
            memory: 0x10_4000,
            frames_per_output: 0,
            options: 1,
        };
        let mut output = ConnectOutput {
            memory: std::ptr::null_mut(),
            result_event: std::ptr::null_mut(),
        };
        let mut handle = std::ptr::null_mut();
        assert_eq!(XApuConnect(&input, &mut output, &mut handle), S_OK);
        let base = output.memory.cast::<u8>();

        let activate = Activate {
            id: id(ACTIVATE, 3),
            channels: 2,
            init_length: 0,
            init: std::ptr::null(),
            start_pitch: 1.0,
            processing_length: 0,
            processing: std::ptr::null_mut(),
        };
        assert_eq!(
            XApuEnqueueCommand(handle, (&raw const activate).cast(), std::ptr::null_mut()),
            S_OK
        );

        // A 20 ms stereo packet of a 440 Hz tone.
        let tone: Vec<f32> = (0..960 * 2)
            .map(|i| ((i / 2) as f32 * 440.0 * std::f32::consts::TAU / 48_000.0).sin() * 0.5)
            .collect();
        let mut encoder = OpusEncoder::new(48_000, 2, Application::Audio).unwrap();
        let mut packet = [0u8; 1500];
        let n = encoder.encode(&tone, 960, &mut packet).unwrap();
        // SAFETY: inside the connection memory.
        unsafe { std::ptr::copy_nonoverlapping(packet.as_ptr(), base, n) };
        let process = Process {
            id: id(PROCESS, 3),
            pitch_ramp: 0.0,
            target_pitch: 1.0,
            first_frame: 0,
            frame_count: 960,
            input_length: n as u32,
            input: base,
            output_length: 0xf00 * 2,
            output: base.wrapping_add(0x14000),
        };
        let mut total = 0;
        assert_eq!(
            XApuEnqueueCommand(handle, (&raw const process).cast(), &mut total),
            S_OK
        );
        assert_eq!(total, 2);
        // Two results queued for stream 3: its queue is full.
        assert_eq!(
            XApuEnqueueCommand(handle, (&raw const process).cast(), &mut total),
            QUEUE_FULL
        );
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while XApuGetResultCount(handle, std::ptr::null_mut()) < 2 {
            assert!(std::time::Instant::now() < deadline, "timed out waiting for async APU results");
            std::thread::yield_now();
        }
        assert_eq!(XApuGetResultCount(handle, std::ptr::null_mut()), 2);

        let mut result = std::mem::MaybeUninit::<ApuResult>::zeroed();
        assert_eq!(XApuDequeueResult(handle, result.as_mut_ptr()), S_OK);
        // SAFETY: written above.
        let first = unsafe { result.assume_init() };
        let (kind, error, context) = (first.id.kind, first.error, first.id.context);
        assert_eq!((kind, error, context), (ACTIVATE, S_OK, 0x1234));
        assert_eq!(XApuDequeueResult(handle, result.as_mut_ptr()), S_OK);
        // SAFETY: written above.
        let decoded = unsafe { result.assume_init() };
        let (kind, error, frames, length) = (
            decoded.id.kind,
            decoded.error,
            decoded.frames,
            decoded.output_length,
        );
        assert_eq!((kind, error, frames, length), (PROCESS, S_OK, 960, 960 * 8));
        // SAFETY: the decoder wrote 960 stereo frames there.
        let pcm =
            unsafe { std::slice::from_raw_parts(base.wrapping_add(0x14000).cast::<f32>(), 1920) };
        let energy: f32 = pcm.iter().map(|s| s * s).sum::<f32>() / 1920.0;
        assert!(energy > 0.01, "decoded a tone, energy {energy}");
        assert_eq!(
            XApuDequeueResult(handle, result.as_mut_ptr()),
            PENDING_RESULTS
        );
        let mut dequeued = 0;
        assert_eq!(XApuGetResultCount(handle, &mut dequeued), 0);
        assert_eq!(dequeued, 2);

        // A process on a stream that was never activated fails in its result.
        let mut stray = process;
        stray.id.stream = 4;
        assert_eq!(
            XApuEnqueueCommand(handle, (&raw const stray).cast(), &mut total),
            S_OK
        );
        assert_eq!(XApuDequeueResult(handle, result.as_mut_ptr()), S_OK);
        // SAFETY: written above.
        let error = unsafe { result.assume_init() }.error;
        assert_eq!(error, INVALID_STREAM);
        assert_eq!(XApuDisconnect(handle), S_OK);
    }

    #[test]
    fn decodes_into_unaligned_output_interleaved_and_deinterleaved() {
        let tone: Vec<f32> = (0..960 * 2)
            .map(|i| {
                let phase = (i / 2) as f32 * std::f32::consts::TAU / 48_000.0;
                if i % 2 == 0 {
                    (phase * 440.0).sin() * 0.5
                } else {
                    (phase * 880.0).sin() * 0.25
                }
            })
            .collect();
        let mut encoder = OpusEncoder::new(48_000, 2, Application::Audio).unwrap();
        let mut packet = [0u8; 1500];
        let n = encoder.encode(&tone, 960, &mut packet).unwrap();

        for (options, deinterleaved) in [(0u32, false), (DEINTERLEAVED_OUTPUT, true)] {
            let input = ConnectInput {
                process: DECODE_OPUS,
                streams: 4,
                commands_per_stream: 4,
                memory: 0x4_0000,
                frames_per_output: 0,
                options,
            };
            let mut output = ConnectOutput {
                memory: std::ptr::null_mut(),
                result_event: std::ptr::null_mut(),
            };
            let mut handle = std::ptr::null_mut();
            assert_eq!(XApuConnect(&input, &mut output, &mut handle), S_OK);
            let base = output.memory.cast::<u8>();

            // Invalid channel counts fail cleanly without activating the stream.
            for bad_channels in [0u32, 3, u32::MAX] {
                let bad = Activate {
                    id: id(ACTIVATE, 0),
                    channels: bad_channels,
                    init_length: 0,
                    init: std::ptr::null(),
                    start_pitch: 1.0,
                    processing_length: 0,
                    processing: std::ptr::null_mut(),
                };
                assert_eq!(
                    XApuEnqueueCommand(handle, (&raw const bad).cast(), std::ptr::null_mut()),
                    S_OK
                );
                let mut res = std::mem::MaybeUninit::<ApuResult>::zeroed();
                assert_eq!(XApuDequeueResult(handle, res.as_mut_ptr()), S_OK);
                // SAFETY: written by `XApuDequeueResult`.
                let err = unsafe { res.assume_init() }.error;
                assert_eq!(err, E_INVALIDARG, "channels={bad_channels}");
            }

            // Activate two identical stereo decoders so aligned and unaligned outputs match bit-for-bit.
            for stream in [0u32, 1] {
                let activate = Activate {
                    id: id(ACTIVATE, stream),
                    channels: 2,
                    init_length: 0,
                    init: std::ptr::null(),
                    start_pitch: 1.0,
                    processing_length: 0,
                    processing: std::ptr::null_mut(),
                };
                assert_eq!(
                    XApuEnqueueCommand(handle, (&raw const activate).cast(), std::ptr::null_mut()),
                    S_OK
                );
                let mut res = std::mem::MaybeUninit::<ApuResult>::zeroed();
                assert_eq!(XApuDequeueResult(handle, res.as_mut_ptr()), S_OK);
                // SAFETY: written by `XApuDequeueResult`.
                let err = unsafe { res.assume_init() }.error;
                assert_eq!(err, S_OK);
            }

            // SAFETY: inside the connection memory.
            unsafe { std::ptr::copy_nonoverlapping(packet.as_ptr(), base, n) };
            let aligned_out = base.wrapping_add(0x10000);
            let unaligned_out = base.wrapping_add(0x20001); // 1 mod 4: misaligned for f32

            for (stream, out_ptr, frame_count) in [
                (0u32, aligned_out, 960u32),
                (1u32, unaligned_out, 960u32),
                (1u32, base.wrapping_add(0x30003), 0u32), // zero frames at misaligned ptr
            ] {
                let proc_cmd = Process {
                    id: id(PROCESS, stream),
                    pitch_ramp: 0.0,
                    target_pitch: 1.0,
                    first_frame: 0,
                    frame_count,
                    input_length: n as u32,
                    input: base,
                    output_length: 960 * 8,
                    output: out_ptr,
                };
                let decoded = run(handle, (&raw const proc_cmd).cast());
                let (err, frames, len) = (decoded.error, decoded.frames, decoded.output_length);
                assert_eq!((err, frames, len), (S_OK, frame_count, frame_count * 8));
            }

            // SAFETY: both output regions are inside connection memory and hold 960 * 8 bytes.
            let (aligned_bytes, unaligned_bytes) = unsafe {
                (
                    std::slice::from_raw_parts(aligned_out, 960 * 8),
                    std::slice::from_raw_parts(unaligned_out, 960 * 8),
                )
            };
            assert_eq!(
                unaligned_bytes, aligned_bytes,
                "unaligned output must match aligned output (deinterleaved={deinterleaved})"
            );
            let samples: Vec<f32> = unaligned_bytes
                .as_chunks::<4>()
                .0
                .iter()
                .map(|c| f32::from_le_bytes(*c))
                .collect();
            let energy: f32 = samples.iter().map(|s| s * s).sum::<f32>() / samples.len() as f32;
            assert!(
                energy > 0.01,
                "expected decoded tone (deinterleaved={deinterleaved}), energy={energy}"
            );
            assert_eq!(XApuDisconnect(handle), S_OK);
        }
    }

    #[test]
    fn converter_compacts_input_lazily_and_reuses_capacity() {
        let mut conv = Converter::new(2, 1.0);
        for f in 0..8 {
            conv.input.push(f as f32);
            conv.input.push(-(f as f32));
        }
        let cap_before = conv.input.capacity();
        // Advance halfway: input_head < len / 2 until consumed >= len / 2.
        let used = conv.run(1.0, 0.0);
        assert_eq!(used, 7);
        assert_eq!(conv.input_head, 0, ">= half consumed should trigger compaction");
        assert_eq!(conv.input_frames(), 1);
        assert_eq!(&conv.input, &[7.0, -7.0]);
        assert_eq!(conv.input.capacity(), cap_before);

        // Append lots so remaining keeps input_head < half, then check output consistency.
        for f in 8..20 {
            conv.input.push(f as f32);
            conv.input.push(-(f as f32));
        }
        conv.input_head = 0;
        // Consume only 2 of 13 frames by temporarily checking compact_input threshold directly.
        conv.input_head = 4; // 4 < 26 / 2
        conv.compact_input();
        assert_eq!(conv.input_head, 4, "prefix under half stays unshifted");
        assert_eq!(conv.input_frames(), 11);

        conv.reset();
        assert_eq!(conv.input_head, 0);
        assert_eq!(conv.input_frames(), 0);
        assert!(conv.output.is_empty());
    }

    #[test]
    fn decode_into_scratch_reuses_buffer_without_shrinking() {
        let tone: Vec<f32> = (0..960)
            .map(|i| (i as f32 * 440.0 * std::f32::consts::TAU / 48_000.0).sin() * 0.5)
            .collect();
        let mut encoder = OpusEncoder::new(48_000, 1, Application::Audio).unwrap();
        let mut packet = [0u8; 1500];
        let n = encoder.encode(&tone, 960, &mut packet).unwrap();

        let mut decoder = OpusDecoder::new(48_000, 1).unwrap();
        let mut scratch = Vec::new();
        let first_len = decode_into_scratch(&mut decoder, &packet[..n], &mut scratch, 0, 960)
            .expect("first decode")
            .len();
        assert_eq!(first_len, 960);
        let cap = scratch.capacity();
        let ptr = scratch.as_ptr();
        assert!(cap >= MAX_FRAMES);

        let second = decode_into_scratch(&mut decoder, &packet[..n], &mut scratch, 10, 100)
            .expect("second decode");
        assert_eq!(second.len(), 100);
        assert_eq!(scratch.capacity(), cap);
        assert_eq!(scratch.as_ptr(), ptr, "scratch buffer should be reused in place");
    }
}

/// Sizes and offsets as the console lays them out.
#[cfg(test)]
mod abi {
    use super::*;

    #[test]
    fn layouts_match_the_console() {
        assert_layout!(ConnectInput, 24, {
            process: 0, streams: 4, commands_per_stream: 8, memory: 12, frames_per_output: 16, options: 20,
        });
        assert_layout!(ConnectOutput, 16, { memory: 0, result_event: 8 });
        assert_layout!(CommandId, 24, { kind: 0, stream: 4, sequence: 8, options: 12, context: 16 });
        assert_layout!(Activate, 56, {
            id: 0, channels: 24, init_length: 28, init: 32, start_pitch: 40, processing_length: 44,
            processing: 48,
        });
        assert_layout!(Process, 64, {
            id: 0, pitch_ramp: 24, target_pitch: 28, first_frame: 32, frame_count: 36,
            input_length: 40, input: 44, output_length: 52, output: 56,
        });
        assert_layout!(ApuResult, 80, {
            id: 0, state: 24, state_data: 28, usec: 36, error: 44, frames: 48, output_length: 52,
            output: 56, pitch: 64, input_length: 68, input: 72,
        });
    }

    /// `LARP_OPUS_CACHE`: a sound played twice the same way, then departing: every output, served or decoded, is
    /// bit for bit a plain decoder's, and the decoder's state after the departure is a plain decoder's.
    #[test]
    fn the_opus_cache_gives_what_a_decode_gives() {
        for channels in [1usize, 2] {
            let mut x: u32 = 0x9E37_79B9 ^ channels as u32;
            let mut noise = |toc: u8| {
                let mut p = vec![toc];
                for _ in 0..80 {
                    x ^= x << 13;
                    x ^= x >> 17;
                    x ^= x << 5;
                    p.push(x as u8);
                }
                p
            };
            let sound: Vec<Vec<u8>> = (0..12).map(|i| noise(if i % 3 == 0 { 0xF8 } else { 0xFC })).collect();
            let depart = [noise(0xF8), noise(0xFC)];
            let one = |d: &mut OpusDecoder, p: &[u8], cached: bool| -> Vec<u32> {
                let mut pcm = vec![0f32; MAX_FRAMES * channels];
                let n = if cached { opus_cache::decode(d, p, MAX_FRAMES, &mut pcm) } else { d.kind.decode(p, MAX_FRAMES, &mut pcm) };
                match n {
                    Ok(n) => pcm[..n * channels].iter().map(|v| v.to_bits()).collect(),
                    Err(()) => vec![u32::MAX],
                }
            };
            let play = |d: &mut OpusDecoder, cached: bool| -> Vec<Vec<u32>> {
                let mut out: Vec<Vec<u32>> = sound.iter().map(|p| one(d, p, cached)).collect();
                d.reset_state().expect("reset");
                out.extend(sound.iter().map(|p| one(d, p, cached)));
                out.extend(depart.iter().map(|p| one(d, p, cached)));
                out
            };
            let plain = play(&mut OpusDecoder::new(48_000, channels).expect("decoder"), false);
            assert!(plain.iter().all(|v| v.first() != Some(&u32::MAX)), "test packets decode");
            let served = opus_cache::N[0].load(std::sync::atomic::Ordering::Relaxed);
            let cached = play(&mut OpusDecoder::new(48_000, channels).expect("decoder"), true);
            assert!(opus_cache::N[0].load(std::sync::atomic::Ordering::Relaxed) >= served + sound.len() as u64, "the second play is served");
            assert_eq!(plain, cached, "channels {channels}");
        }
    }
}
