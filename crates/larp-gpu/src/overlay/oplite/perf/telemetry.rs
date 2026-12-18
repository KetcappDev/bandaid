// What the oplite performance panel reads from the system.
//! What the performance panel reads from the system rather than from the
//! layer, on the panel's own thread only (never the present's): the
//! processor's model, cores and L3, each processor's load
//! (`NtQuerySystemInformation`, `SystemProcessorPerformanceInformation`),
//! the process's share, the PC's memory, and, on an NVIDIA card, its load,
//! clock, temperature, power and fan from NVML (`nvml.dll`, the driver's,
//! loaded from System32 the first time the panel shows; nothing is loaded
//! while it never shows).

use std::ffi::c_void;
use std::time::Instant;

use windows_sys::Win32::Foundation::FILETIME;
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryExW};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

fn ticks(t: FILETIME) -> u64 {
    u64::from(t.dwHighDateTime) << 32 | u64::from(t.dwLowDateTime)
}

/// Port: the host's card (`crate::host::adapter_info`): its vendor, its name and its own memory, the name read from
/// DXGI's adapter of that vendor and memory (the first of the vendor's where none has that memory).
pub(super) fn card() -> Option<(u32, String, u64)> {
    use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1};
    let (vendor, memory) = crate::host::adapter_info()?;
    // SAFETY: plain DXGI factory enumeration and descriptor queries.
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1().ok()?;
        let mut found: Option<String> = None;
        let mut i = 0;
        while let Ok(adapter) = factory.EnumAdapters1(i) {
            i += 1;
            let Ok(desc) = adapter.GetDesc1() else { continue };
            if desc.VendorId != vendor {
                continue;
            }
            let n = desc.Description.iter().position(|&c| c == 0).unwrap_or(desc.Description.len());
            let name = String::from_utf16_lossy(&desc.Description[..n]).trim().to_owned();
            let exact = desc.DedicatedVideoMemory as u64 == memory;
            if found.is_none() || exact {
                found = Some(name);
            }
            if exact {
                break;
            }
        }
        Some((vendor, found.unwrap_or_default(), memory))
    }
}

/// The processor as it stays for the run.
pub(super) struct CpuInfo {
    pub(super) name: String,
    pub(super) cores: u32,
    pub(super) threads: u32,
    /// Bytes of L3 cache, all of it.
    pub(super) l3: u64,
}

/// Cores, logical processors and L3 bytes from the records
/// `GetLogicalProcessorInformationEx(RelationAll)` returns.
pub(super) fn topology(bytes: &[u8]) -> (u32, u32, u64) {
    let (mut cores, mut threads, mut l3) = (0u32, 0u32, 0u64);
    let u32_at = |at: usize| bytes.get(at..at + 4).map_or(0, |b| u32::from_le_bytes(b.try_into().unwrap_or_default()));
    let mut at = 0usize;
    while at + 8 <= bytes.len() {
        let (kind, size) = (u32_at(at), u32_at(at + 4) as usize);
        if size == 0 {
            break;
        }
        match kind {
            // RelationProcessorCore: GroupCount at 30, the groups' masks from 32.
            0 => {
                cores += 1;
                let groups = bytes.get(at + 30..at + 32).map_or(0, |b| u16::from_le_bytes([b[0], b[1]])) as usize;
                for g in 0..groups {
                    let m = at + 32 + 16 * g;
                    if let Some(b) = bytes.get(m..m + 8) {
                        threads += u64::from_le_bytes(b.try_into().unwrap_or_default()).count_ones();
                    }
                }
            }
            // RelationCache: Level at 8, CacheSize at 12.
            2 if bytes.get(at + 8) == Some(&3) => l3 += u64::from(u32_at(at + 12)),
            _ => {}
        }
        at += size;
    }
    (cores, threads, l3)
}

pub(super) fn cpu_info() -> CpuInfo {
    use windows_sys::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW};
    use windows_sys::Win32::System::SystemInformation::GetLogicalProcessorInformationEx;
    let mut name = [0u16; 128];
    let mut len = (name.len() * 2) as u32;
    let (key, value) = (wide(r"HARDWARE\DESCRIPTION\System\CentralProcessor\0"), wide("ProcessorNameString"));
    // SAFETY: a sized buffer and its size in bytes.
    let read = unsafe {
        RegGetValueW(HKEY_LOCAL_MACHINE, key.as_ptr(), value.as_ptr(), RRF_RT_REG_SZ, std::ptr::null_mut(), name.as_mut_ptr().cast(), &mut len)
    };
    let name = if read == 0 {
        let n = name.iter().position(|&c| c == 0).unwrap_or(name.len());
        String::from_utf16_lossy(&name[..n]).split_whitespace().collect::<Vec<_>>().join(" ")
    } else {
        String::new()
    };
    const ALL: i32 = 0xFFFF;
    let mut len = 0u32;
    // SAFETY: asks the size first, then fills a buffer of it (u64s, for the records' alignment).
    let (cores, threads, l3) = unsafe {
        GetLogicalProcessorInformationEx(ALL, std::ptr::null_mut(), &mut len);
        let mut buffer = vec![0u64; (len as usize).div_ceil(8)];
        if len > 0 && GetLogicalProcessorInformationEx(ALL, buffer.as_mut_ptr().cast(), &mut len) != 0 {
            topology(std::slice::from_raw_parts(buffer.as_ptr().cast::<u8>(), len as usize))
        } else {
            (0, 0, 0)
        }
    };
    CpuInfo { name, cores, threads, l3 }
}

/// Each processor's load and the process's, from one sample to the next.
pub(super) struct CpuLoad {
    query: Option<unsafe extern "system" fn(u32, *mut c_void, u32, *mut u32) -> i32>,
    /// Per processor: idle and all time (100 ns) at the last sample; the
    /// process's time and when.
    last: Vec<(u64, u64)>,
    process: (u64, Instant),
}

/// Loads in percent: the process's (of the whole machine), the system's
/// (the processors' mean) and each processor's.
#[derive(Default, Clone)]
pub(super) struct CpuNow {
    pub(super) process: f32,
    pub(super) system: f32,
    pub(super) each: Vec<f32>,
}

/// A processor's load in percent from its idle and all time then and now.
pub(super) fn load(then: (u64, u64), now: (u64, u64)) -> f32 {
    let (idle, all) = (now.0.saturating_sub(then.0), now.1.saturating_sub(then.1));
    if all == 0 { 0.0 } else { (100.0 * (1.0 - idle as f64 / all as f64)).clamp(0.0, 100.0) as f32 }
}

impl CpuLoad {
    pub(super) fn new() -> CpuLoad {
        // SAFETY: ntdll is always loaded; the export has this signature.
        let query = unsafe {
            let ntdll = GetModuleHandleW(wide("ntdll.dll").as_ptr());
            if ntdll.is_null() {
                None
            } else {
                GetProcAddress(ntdll, c"NtQuerySystemInformation".as_ptr().cast()).map(|f| std::mem::transmute(f))
            }
        };
        CpuLoad { query, last: Vec::new(), process: (process_time(), Instant::now()) }
    }

    /// Per processor (of the first group): idle and all time.
    fn times(&self) -> Vec<(u64, u64)> {
        // SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION: idle, kernel (idle in it),
        // user, DPC, interrupt times and a count; 48 bytes.
        const CLASS: u32 = 8;
        const EACH: usize = 48;
        let Some(query) = self.query else { return Vec::new() };
        let mut buffer = vec![0u64; 64 * EACH / 8];
        let mut len = 0u32;
        // SAFETY: a buffer of the size given.
        let status = unsafe { query(CLASS, buffer.as_mut_ptr().cast(), (buffer.len() * 8) as u32, &mut len) };
        if status < 0 {
            return Vec::new();
        }
        (0..(len as usize / EACH).min(64))
            .map(|i| {
                let w = &buffer[i * EACH / 8..];
                (w[0], w[1] + w[2])
            })
            .collect()
    }

    pub(super) fn sample(&mut self) -> CpuNow {
        let now = self.times();
        let each: Vec<f32> = if now.len() == self.last.len() {
            self.last.iter().zip(&now).map(|(&a, &b)| load(a, b)).collect()
        } else {
            vec![0.0; now.len()]
        };
        self.last = now;
        let (time, at) = (process_time(), Instant::now());
        let wall = at.duration_since(self.process.1).as_secs_f64() * 1e7 * each.len().max(1) as f64;
        let process = if wall > 0.0 { (time.saturating_sub(self.process.0) as f64 / wall * 100.0).clamp(0.0, 100.0) } else { 0.0 };
        self.process = (time, at);
        let system = if each.is_empty() { 0.0 } else { each.iter().sum::<f32>() / each.len() as f32 };
        CpuNow { process: process as f32, system, each }
    }
}

/// The process's processor time so far (100 ns).
fn process_time() -> u64 {
    let mut t = [FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 }; 4];
    let [a, b, c, d] = &mut t;
    // SAFETY: our own process and four out structures.
    unsafe { GetProcessTimes(GetCurrentProcess(), a, b, c, d) };
    ticks(t[2]) + ticks(t[3])
}

/// Seconds since the process started.
pub(super) fn session_seconds() -> u64 {
    use windows_sys::Win32::System::SystemInformation::GetSystemTimeAsFileTime;
    let mut t = [FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 }; 5];
    let [a, b, c, d, now] = &mut t;
    // SAFETY: as above.
    unsafe {
        GetProcessTimes(GetCurrentProcess(), a, b, c, d);
        GetSystemTimeAsFileTime(now);
    }
    ticks(t[4]).saturating_sub(ticks(t[0])) / 10_000_000
}

/// The PC's memory: the process's working set and commit, the memory in
/// use and all of it (bytes).
pub(super) fn ram() -> [u64; 4] {
    use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    let mut c = PROCESS_MEMORY_COUNTERS { cb: size_of::<PROCESS_MEMORY_COUNTERS>() as u32, ..Default::default() };
    let mut m = MEMORYSTATUSEX { dwLength: size_of::<MEMORYSTATUSEX>() as u32, ..Default::default() };
    // SAFETY: sized structures, our own process.
    unsafe {
        K32GetProcessMemoryInfo(GetCurrentProcess(), &mut c, c.cb);
        GlobalMemoryStatusEx(&mut m);
    }
    [c.WorkingSetSize as u64, crate::host::private_bytes(), m.ullTotalPhys.saturating_sub(m.ullAvailPhys), m.ullTotalPhys]
}

/// The card's own figures, where NVML has them; a missing one is left out.
#[derive(Default, Clone)]
pub(super) struct GpuNow {
    pub(super) load: Option<u32>,
    pub(super) clock_mhz: Option<u32>,
    pub(super) temp_c: Option<u32>,
    /// Watts drawn, and the limit enforced.
    pub(super) power_w: Option<(f32, Option<f32>)>,
    /// The fan's speed as a share of its most; none where NVML has no
    /// fan to tell of (the row is left out).
    pub(super) fan: Option<u32>,
    /// Its turns a minute, where the driver tells them.
    pub(super) fan_rpm: Option<u32>,
}

/// NVML's `nvmlFanSpeedInfo_t`, version 1: the fan asked of and its speed.
#[repr(C)]
struct FanSpeedInfo {
    version: u32,
    fan: u32,
    speed: u32,
}

type Dev = *mut c_void;

/// NVML's calls the panel uses, for one card.
pub(super) struct Nvml {
    dev: Dev,
    utilization: unsafe extern "C" fn(Dev, *mut [u32; 2]) -> i32,
    clock: unsafe extern "C" fn(Dev, u32, *mut u32) -> i32,
    temperature: unsafe extern "C" fn(Dev, u32, *mut u32) -> i32,
    power: unsafe extern "C" fn(Dev, *mut u32) -> i32,
    limit: unsafe extern "C" fn(Dev, *mut u32) -> i32,
    fan: unsafe extern "C" fn(Dev, *mut u32) -> i32,
    /// `nvmlDeviceGetFanSpeedRPM`, in drivers from 2024 on.
    fan_rpm: Option<unsafe extern "C" fn(Dev, *mut FanSpeedInfo) -> i32>,
    pub(super) name: String,
    pub(super) driver: String,
    pub(super) memory: u64,
}

fn text(buffer: &[u8]) -> String {
    let n = buffer.iter().position(|&b| b == 0).unwrap_or(buffer.len());
    String::from_utf8_lossy(&buffer[..n]).trim().to_string()
}

impl Nvml {
    /// NVML for the card named `card` (the host adapter's name; the first
    /// card where none matches), from the driver's `nvml.dll` in System32
    /// (or NVSMI's folder on older drivers); `None` without it.
    pub(super) fn open(card: &str) -> Option<Nvml> {
        /// `LOAD_LIBRARY_SEARCH_SYSTEM32`: never the game's folder.
        const SYSTEM32: u32 = 0x800;
        // SAFETY: loading a system library and resolving its exports by the
        // signatures of NVML's header (`nvml.h`); the device handle is NVML's
        // own, kept for the run (NVML is never shut down: it stays loaded).
        unsafe {
            let mut module = LoadLibraryExW(wide("nvml.dll").as_ptr(), std::ptr::null_mut(), SYSTEM32);
            if module.is_null() {
                let nvsmi = wide(r"C:\Program Files\NVIDIA Corporation\NVSMI\nvml.dll");
                module = LoadLibraryExW(nvsmi.as_ptr(), std::ptr::null_mut(), 0);
            }
            if module.is_null() {
                return None;
            }
            macro_rules! get {
                ($name:literal) => {
                    std::mem::transmute::<unsafe extern "system" fn() -> isize, _>(GetProcAddress(module, concat!($name, "\0").as_ptr())?)
                };
            }
            let init: unsafe extern "C" fn() -> i32 = get!("nvmlInit_v2");
            if init() != 0 {
                return None;
            }
            let count: unsafe extern "C" fn(*mut u32) -> i32 = get!("nvmlDeviceGetCount_v2");
            let by_index: unsafe extern "C" fn(u32, *mut Dev) -> i32 = get!("nvmlDeviceGetHandleByIndex_v2");
            let name_of: unsafe extern "C" fn(Dev, *mut u8, u32) -> i32 = get!("nvmlDeviceGetName");
            let memory_of: unsafe extern "C" fn(Dev, *mut [u64; 3]) -> i32 = get!("nvmlDeviceGetMemoryInfo");
            let driver_of: unsafe extern "C" fn(*mut u8, u32) -> i32 = get!("nvmlSystemGetDriverVersion");
            let mut n = 0u32;
            if count(&mut n) != 0 || n == 0 {
                return None;
            }
            let mut found: Option<(Dev, String)> = None;
            for i in 0..n {
                let mut dev: Dev = std::ptr::null_mut();
                if by_index(i, &mut dev) != 0 {
                    continue;
                }
                let mut buffer = [0u8; 96];
                name_of(dev, buffer.as_mut_ptr(), buffer.len() as u32);
                let name = text(&buffer);
                let matches = !card.is_empty() && card.contains(name.trim_start_matches("NVIDIA ").trim());
                if found.is_none() || matches {
                    found = Some((dev, name));
                }
                if matches {
                    break;
                }
            }
            let (dev, name) = found?;
            let mut memory = [0u64; 3];
            memory_of(dev, &mut memory);
            let mut buffer = [0u8; 80];
            driver_of(buffer.as_mut_ptr(), buffer.len() as u32);
            Some(Nvml {
                dev,
                utilization: get!("nvmlDeviceGetUtilizationRates"),
                clock: get!("nvmlDeviceGetClockInfo"),
                temperature: get!("nvmlDeviceGetTemperature"),
                power: get!("nvmlDeviceGetPowerUsage"),
                limit: get!("nvmlDeviceGetEnforcedPowerLimit"),
                fan: get!("nvmlDeviceGetFanSpeed"),
                fan_rpm: GetProcAddress(module, c"nvmlDeviceGetFanSpeedRPM".as_ptr().cast())
                    .map(|f| std::mem::transmute::<unsafe extern "system" fn() -> isize, unsafe extern "C" fn(Dev, *mut FanSpeedInfo) -> i32>(f)),
                name,
                driver: text(&buffer),
                memory: memory[0],
            })
        }
    }

    pub(super) fn sample(&self) -> GpuNow {
        let one = |f: &dyn Fn(*mut u32) -> i32| {
            let mut v = 0u32;
            (f(&mut v) == 0).then_some(v)
        };
        // SAFETY: NVML's calls on its own device handle, with out values of
        // the sizes its header gives.
        unsafe {
            let mut rates = [0u32; 2];
            let load = ((self.utilization)(self.dev, &mut rates) == 0).then_some(rates[0]);
            // NVML_CLOCK_GRAPHICS, NVML_TEMPERATURE_GPU.
            let clock_mhz = one(&|v| (self.clock)(self.dev, 0, v));
            let temp_c = one(&|v| (self.temperature)(self.dev, 0, v));
            let power_w = one(&|v| (self.power)(self.dev, v))
                .map(|mw| (mw as f32 / 1000.0, one(&|v| (self.limit)(self.dev, v)).map(|mw| mw as f32 / 1000.0)));
            let fan = one(&|v| (self.fan)(self.dev, v));
            let fan_rpm = self.fan_rpm.filter(|_| fan.is_some()).and_then(|f| {
                let mut info = FanSpeedInfo { version: size_of::<FanSpeedInfo>() as u32 | 1 << 24, fan: 0, speed: 0 };
                (f(self.dev, &mut info) == 0).then_some(info.speed)
            });
            GpuNow { load, clock_mhz, temp_c, power_w, fan, fan_rpm }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_processors_load_is_its_busy_share_between_samples() {
        assert_eq!(load((0, 0), (50, 100)), 50.0);
        assert_eq!(load((100, 200), (100, 300)), 100.0);
        assert_eq!(load((10, 10), (10, 10)), 0.0);
    }
}
