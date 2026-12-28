//! Hardware capability discovery, live CPU/RAM/GPU/VRAM/thermal telemetry, and adaptive
//! concurrency budgeting.
//!
//! Probes actual host hardware dynamically on Windows (Win32 `GlobalMemoryStatusEx`,
//! `GetSystemInfo`, `GetSystemPowerStatus`, DXGI `IDXGIFactory1`, and dynamic `nvml.dll` for
//! NVIDIA RTX GPUs) and macOS/Linux (`sysctl` / `/proc/meminfo`), falling back gracefully
//! whenever discrete GPU drivers are absent.
#![allow(dead_code)]

use std::path::PathBuf;
use std::time::Instant;

use serde_json::{json, Value};

/// Threshold below which free VRAM triggers conservative local-model / worker throttling (1.5 GiB).
pub const MIN_SAFE_FREE_VRAM_MIB: u64 = 1536;
/// Known GPU-intensive creative, rendering, video-generation, and gaming executables.
pub const CREATIVE_OR_GPU_HEAVY_PROCS: &[&str] = &[
    "blender.exe",
    "unrealengine.exe",
    "ue4editor.exe",
    "unrealeditor.exe",
    "unity.exe",
    "afterfx.exe",
    "adobe premiere pro.exe",
    "resolve.exe",
    "davinci resolve.exe",
    "maya.exe",
    "3dsmax.exe",
    "cinema 4d.exe",
    "houdini.exe",
    "obs64.exe",
    "comfyui.exe",
    "touchdesigner.exe",
    "cyberpunk2077.exe",
    "valorant-win64-shipping.exe",
    "cs2.exe",
];

#[derive(Clone, Debug)]
pub struct GpuInfo {
    pub name: String,
    pub vendor: String,
    pub dedicated_vram_mib: u64,
    pub free_vram_mib: Option<u64>,
    pub utilization_pct: Option<u32>,
    pub temperature_c: Option<u32>,
    pub nvml_available: bool,
}

#[derive(Clone, Debug)]
pub struct HardwareProfile {
    pub os: &'static str,
    pub arch: &'static str,
    pub logical_cpus: usize,
    pub total_ram_bytes: u64,
    pub avail_ram_bytes: u64,
    pub on_battery: bool,
    pub power_saver: bool,
    pub gpus: Vec<GpuInfo>,
}

#[derive(Clone, Debug)]
pub struct AdaptiveBudget {
    pub max_total_workers: usize,
    pub max_browser_workers: usize,
    pub max_desktop_workers: usize,
    pub allow_local_gpu_inference: bool,
    pub recommended_llm_ctx: u32,
    pub throttled_reason: Option<String>,
    pub active_heavy_apps: Vec<String>,
}

impl HardwareProfile {
    pub fn detect() -> Self {
        let logical_cpus = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4);
        let (total_ram_bytes, avail_ram_bytes) = query_memory_bytes();
        let (on_battery, power_saver) = query_power_state();
        let gpus = query_gpus();
        Self {
            os: std::env::consts::OS,
            arch: std::env::consts::ARCH,
            logical_cpus,
            total_ram_bytes,
            avail_ram_bytes,
            on_battery,
            power_saver,
            gpus,
        }
    }

    pub fn primary_gpu(&self) -> Option<&GpuInfo> {
        self.gpus.iter().max_by_key(|g| g.dedicated_vram_mib)
    }

    pub fn total_ram_gib(&self) -> f64 {
        self.total_ram_bytes as f64 / (1024.0 * 1024.0 * 1024.0)
    }

    pub fn avail_ram_gib(&self) -> f64 {
        self.avail_ram_bytes as f64 / (1024.0 * 1024.0 * 1024.0)
    }

    /// Compute an adaptive worker & GPU inference budget respecting active creative/GPU workloads.
    pub fn recommend_budget(&self, running_process_names: &[String]) -> AdaptiveBudget {
        let mut heavy_hits: Vec<String> = Vec::new();
        for p in running_process_names {
            let lower = p.trim().to_ascii_lowercase();
            if CREATIVE_OR_GPU_HEAVY_PROCS.iter().any(|&h| lower == h)
                && !heavy_hits.contains(&lower)
            {
                heavy_hits.push(lower);
            }
        }

        let gpu = self.primary_gpu();
        let gpu_busy = gpu.and_then(|g| g.utilization_pct).is_some_and(|u| u >= 70);
        let low_vram = gpu
            .and_then(|g| g.free_vram_mib)
            .is_some_and(|free| free < MIN_SAFE_FREE_VRAM_MIB);
        let hot_gpu = gpu.and_then(|g| g.temperature_c).is_some_and(|t| t >= 83);
        let low_ram = self.avail_ram_bytes > 0 && self.avail_ram_bytes < 2 * 1024 * 1024 * 1024;

        let mut reasons = Vec::new();
        if !heavy_hits.is_empty() {
            reasons.push(format!(
                "creative/GPU workload active ({})",
                heavy_hits.join(", ")
            ));
        }
        if gpu_busy {
            reasons.push("GPU utilization >= 70%".into());
        }
        if low_vram {
            reasons.push(format!("free VRAM < {MIN_SAFE_FREE_VRAM_MIB} MiB"));
        }
        if hot_gpu {
            reasons.push("GPU temperature >= 83C".into());
        }
        if self.on_battery || self.power_saver {
            reasons.push("battery / power-saver mode".into());
        }
        if low_ram {
            reasons.push("available RAM < 2 GiB".into());
        }

        let base_workers =
            if self.logical_cpus >= 12 && self.total_ram_bytes >= 16 * 1024 * 1024 * 1024 {
                8
            } else if self.logical_cpus >= 8 {
                6
            } else {
                4
            };

        let throttled = !reasons.is_empty();
        let max_total_workers = if low_ram || self.power_saver {
            2
        } else if throttled {
            (base_workers / 2).max(2)
        } else {
            base_workers
        };
        let max_browser_workers = if throttled {
            max_total_workers.min(3)
        } else {
            max_total_workers.min(8)
        };
        let max_desktop_workers = if throttled { 2 } else { 4 };

        let has_discrete_vram = gpu.is_some_and(|g| g.dedicated_vram_mib >= 4096);
        let allow_local_gpu_inference =
            has_discrete_vram && !low_vram && !gpu_busy && !hot_gpu && heavy_hits.is_empty();

        let recommended_llm_ctx =
            if !allow_local_gpu_inference || self.total_ram_bytes <= 8 * 1024 * 1024 * 1024 {
                4096
            } else {
                8192
            };

        AdaptiveBudget {
            max_total_workers,
            max_browser_workers,
            max_desktop_workers,
            allow_local_gpu_inference,
            recommended_llm_ctx,
            throttled_reason: if reasons.is_empty() {
                None
            } else {
                Some(reasons.join("; "))
            },
            active_heavy_apps: heavy_hits,
        }
    }

    pub fn to_json(&self, budget: &AdaptiveBudget) -> Value {
        let gpus_json: Vec<Value> = self
            .gpus
            .iter()
            .map(|g| {
                json!({
                    "name": g.name,
                    "vendor": g.vendor,
                    "dedicated_vram_mib": g.dedicated_vram_mib,
                    "free_vram_mib": g.free_vram_mib,
                    "utilization_pct": g.utilization_pct,
                    "temperature_c": g.temperature_c,
                    "nvml_available": g.nvml_available,
                })
            })
            .collect();
        json!({
            "os": self.os,
            "arch": self.arch,
            "logical_cpus": self.logical_cpus,
            "total_ram_bytes": self.total_ram_bytes,
            "avail_ram_bytes": self.avail_ram_bytes,
            "total_ram_gib": (self.total_ram_gib() * 100.0).round() / 100.0,
            "avail_ram_gib": (self.avail_ram_gib() * 100.0).round() / 100.0,
            "on_battery": self.on_battery,
            "power_saver": self.power_saver,
            "gpus": gpus_json,
            "adaptive_budget": {
                "max_total_workers": budget.max_total_workers,
                "max_browser_workers": budget.max_browser_workers,
                "max_desktop_workers": budget.max_desktop_workers,
                "allow_local_gpu_inference": budget.allow_local_gpu_inference,
                "recommended_llm_ctx": budget.recommended_llm_ctx,
                "throttled_reason": budget.throttled_reason,
                "active_heavy_apps": budget.active_heavy_apps,
            }
        })
    }
}

/// Quick non-destructive local CPU, memory-bandwidth, and temp-disk I/O microbenchmark.
pub fn benchmark_host_micro() -> Value {
    // 1. CPU SHA-256 throughput over 8 MiB in memory.
    use sha2::{Digest, Sha256};
    let payload = vec![0x5Au8; 1024 * 1024];
    let t_cpu = Instant::now();
    let mut acc = 0u8;
    for _ in 0..8 {
        let d = Sha256::digest(&payload);
        acc ^= d[0];
    }
    let cpu_sha256_8mib_ms = t_cpu.elapsed().as_secs_f64() * 1000.0;

    // 2. Memory copy bandwidth over 32 MiB.
    let src = vec![acc.wrapping_add(1); 32 * 1024 * 1024];
    let mut dst = vec![0u8; 32 * 1024 * 1024];
    let t_mem = Instant::now();
    dst.copy_from_slice(&src);
    std::hint::black_box(&dst);
    let mem_copy_32mib_ms = t_mem.elapsed().as_secs_f64() * 1000.0;

    // 3. Temp directory atomic write + read over 4 MiB.
    let mut disk_write_4mib_ms = None::<f64>;
    let mut disk_read_4mib_ms = None::<f64>;
    if let Ok(dir) = crate::fsutil::private_temp_dir() {
        let p: PathBuf = dir.join(format!("hw-bench-{}.bin", std::process::id()));
        let block = vec![0xA5u8; 4 * 1024 * 1024];
        let tw = Instant::now();
        if crate::fsutil::atomic_write(&p, &block, true).is_ok() {
            disk_write_4mib_ms = Some(tw.elapsed().as_secs_f64() * 1000.0);
            let tr = Instant::now();
            if let Ok(read_back) = std::fs::read(&p) {
                std::hint::black_box(read_back.len());
                disk_read_4mib_ms = Some(tr.elapsed().as_secs_f64() * 1000.0);
            }
            let _ = std::fs::remove_file(&p);
        }
    }

    let hw = HardwareProfile::detect();
    let procs = list_running_exe_names();
    let budget = hw.recommend_budget(&procs);
    json!({
        "hardware": hw.to_json(&budget),
        "microbenchmarks": {
            "cpu_sha256_8mib_ms": (cpu_sha256_8mib_ms * 100.0).round() / 100.0,
            "mem_copy_32mib_ms": (mem_copy_32mib_ms * 100.0).round() / 100.0,
            "disk_atomic_write_4mib_ms": disk_write_4mib_ms.map(|v| (v * 100.0).round() / 100.0),
            "disk_read_4mib_ms": disk_read_4mib_ms.map(|v| (v * 100.0).round() / 100.0),
        }
    })
}

/// Return current process working-set / RSS memory in bytes when available.
pub fn current_process_rss_bytes() -> Option<u64> {
    #[cfg(windows)]
    {
        #[repr(C)]
        struct ProcessMemoryCounters {
            cb: u32,
            page_fault_count: u32,
            peak_working_set_size: usize,
            working_set_size: usize,
            quota_peak_paged_pool_usage: usize,
            quota_paged_pool_usage: usize,
            quota_peak_non_paged_pool_usage: usize,
            quota_non_paged_pool_usage: usize,
            pagefile_usage: usize,
            peak_pagefile_usage: usize,
        }
        #[link(name = "psapi")]
        extern "system" {
            fn K32GetProcessMemoryInfo(
                process: *mut std::ffi::c_void,
                ppsmemcounters: *mut ProcessMemoryCounters,
                cb: u32,
            ) -> i32;
        }
        unsafe {
            let cur = windows::Win32::System::Threading::GetCurrentProcess();
            let mut pmc = std::mem::zeroed::<ProcessMemoryCounters>();
            pmc.cb = std::mem::size_of::<ProcessMemoryCounters>() as u32;
            if K32GetProcessMemoryInfo(cur.0, &mut pmc, pmc.cb) != 0 {
                return Some(pmc.working_set_size as u64);
            }
        }
        None
    }
    #[cfg(target_os = "linux")]
    {
        let s = std::fs::read_to_string("/proc/self/statm").ok()?;
        let pages = s.split_whitespace().nth(1)?.parse::<u64>().ok()?;
        Some(pages * 4096)
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        None
    }
}

pub fn list_running_exe_names() -> Vec<String> {
    #[cfg(windows)]
    {
        crate::platform::win::list_visible_exe_names()
    }
    #[cfg(not(windows))]
    {
        Vec::new()
    }
}

#[cfg(windows)]
pub fn query_memory_bytes() -> (u64, u64) {
    #[repr(C)]
    struct MemoryStatusEx {
        dw_length: u32,
        dw_memory_load: u32,
        ull_total_phys: u64,
        ull_avail_phys: u64,
        ull_total_page_file: u64,
        ull_avail_page_file: u64,
        ull_total_virtual: u64,
        ull_avail_virtual: u64,
        ull_avail_extended_virtual: u64,
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GlobalMemoryStatusEx(lpbuffer: *mut MemoryStatusEx) -> i32;
    }
    unsafe {
        let mut ms = std::mem::zeroed::<MemoryStatusEx>();
        ms.dw_length = std::mem::size_of::<MemoryStatusEx>() as u32;
        if GlobalMemoryStatusEx(&mut ms) != 0 {
            return (ms.ull_total_phys, ms.ull_avail_phys);
        }
    }
    (0, 0)
}

#[cfg(target_os = "macos")]
pub fn query_memory_bytes() -> (u64, u64) {
    let total = crate::brain::provider::total_ram_bytes().unwrap_or(0);
    (total, total / 2)
}

#[cfg(target_os = "linux")]
pub fn query_memory_bytes() -> (u64, u64) {
    let mut total = 0u64;
    let mut avail = 0u64;
    if let Ok(raw) = std::fs::read_to_string("/proc/meminfo") {
        for line in raw.lines() {
            if let Some(r) = line.strip_prefix("MemTotal:") {
                total = r
                    .split_whitespace()
                    .next()
                    .and_then(|s| s.parse::<u64>().ok())
                    .unwrap_or(0)
                    * 1024;
            } else if let Some(r) = line.strip_prefix("MemAvailable:") {
                avail = r
                    .split_whitespace()
                    .next()
                    .and_then(|s| s.parse::<u64>().ok())
                    .unwrap_or(0)
                    * 1024;
            }
        }
    }
    (total, avail)
}

#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
pub fn query_memory_bytes() -> (u64, u64) {
    (0, 0)
}

#[cfg(windows)]
fn query_power_state() -> (bool, bool) {
    #[repr(C)]
    struct SystemPowerStatus {
        ac_line_status: u8,
        battery_flag: u8,
        battery_life_percent: u8,
        system_status_flag: u8,
        battery_life_time: u32,
        battery_full_life_time: u32,
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GetSystemPowerStatus(lpsystempowerstatus: *mut SystemPowerStatus) -> i32;
    }
    unsafe {
        let mut sps = std::mem::zeroed::<SystemPowerStatus>();
        if GetSystemPowerStatus(&mut sps) != 0 {
            let on_battery = sps.ac_line_status == 0;
            let power_saver = sps.system_status_flag == 1;
            return (on_battery, power_saver);
        }
    }
    (false, false)
}

#[cfg(not(windows))]
fn query_power_state() -> (bool, bool) {
    (false, false)
}

#[cfg(windows)]
fn query_gpus() -> Vec<GpuInfo> {
    // 1. Try dynamic NVML (`nvml.dll`) first for zero-subprocess, sub-millisecond NVIDIA RTX telemetry.
    let mut out = query_nvml_gpus();
    if !out.is_empty() {
        return out;
    }
    // 2. Fallback: query Win32 DXGI adapter descriptions via `dxgi.dll` if NVML is absent.
    out = query_dxgi_gpus();
    out
}

#[cfg(not(windows))]
fn query_gpus() -> Vec<GpuInfo> {
    Vec::new()
}

#[cfg(windows)]
fn query_nvml_gpus() -> Vec<GpuInfo> {
    use std::ffi::{c_char, c_uint, c_void};
    use windows::core::{s, w};
    use windows::Win32::Foundation::FreeLibrary;
    use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};

    #[repr(C)]
    struct NvmlMemory {
        total: u64,
        free: u64,
        used: u64,
    }
    #[repr(C)]
    struct NvmlUtilization {
        gpu: c_uint,
        memory: c_uint,
    }

    type NvmlInitFn = unsafe extern "C" fn() -> i32;
    type NvmlShutdownFn = unsafe extern "C" fn() -> i32;
    type NvmlGetCountFn = unsafe extern "C" fn(*mut c_uint) -> i32;
    type NvmlGetHandleFn = unsafe extern "C" fn(c_uint, *mut *mut c_void) -> i32;
    type NvmlGetNameFn = unsafe extern "C" fn(*mut c_void, *mut c_char, c_uint) -> i32;
    type NvmlGetMemFn = unsafe extern "C" fn(*mut c_void, *mut NvmlMemory) -> i32;
    type NvmlGetUtilFn = unsafe extern "C" fn(*mut c_void, *mut NvmlUtilization) -> i32;
    type NvmlGetTempFn = unsafe extern "C" fn(*mut c_void, c_uint, *mut c_uint) -> i32;

    unsafe {
        let hmod = LoadLibraryW(w!("nvml.dll"))
            .or_else(|_| LoadLibraryW(w!(r"C:\Windows\System32\nvml.dll")));
        let Ok(lib) = hmod else {
            return Vec::new();
        };
        let mut gpus = Vec::new();
        let init =
            GetProcAddress(lib, s!("nvmlInit_v2")).or_else(|| GetProcAddress(lib, s!("nvmlInit")));
        let shutdown = GetProcAddress(lib, s!("nvmlShutdown"));
        let get_count = GetProcAddress(lib, s!("nvmlDeviceGetCount_v2"))
            .or_else(|| GetProcAddress(lib, s!("nvmlDeviceGetCount")));
        let get_handle = GetProcAddress(lib, s!("nvmlDeviceGetHandleByIndex_v2"))
            .or_else(|| GetProcAddress(lib, s!("nvmlDeviceGetHandleByIndex")));
        let get_name = GetProcAddress(lib, s!("nvmlDeviceGetName"));
        let get_mem = GetProcAddress(lib, s!("nvmlDeviceGetMemoryInfo"));
        let get_util = GetProcAddress(lib, s!("nvmlDeviceGetUtilizationRates"));
        let get_temp = GetProcAddress(lib, s!("nvmlDeviceGetTemperature"));

        if let (Some(init), Some(get_count), Some(get_handle), Some(get_name), Some(get_mem)) =
            (init, get_count, get_handle, get_name, get_mem)
        {
            let init_fn: NvmlInitFn = std::mem::transmute(init);
            if init_fn() == 0 {
                let count_fn: NvmlGetCountFn = std::mem::transmute(get_count);
                let handle_fn: NvmlGetHandleFn = std::mem::transmute(get_handle);
                let name_fn: NvmlGetNameFn = std::mem::transmute(get_name);
                let mem_fn: NvmlGetMemFn = std::mem::transmute(get_mem);
                let util_fn: Option<NvmlGetUtilFn> = get_util.map(|f| std::mem::transmute(f));
                let temp_fn: Option<NvmlGetTempFn> = get_temp.map(|f| std::mem::transmute(f));

                let mut count: c_uint = 0;
                if count_fn(&mut count) == 0 {
                    for idx in 0..count.min(8) {
                        let mut dev: *mut c_void = std::ptr::null_mut();
                        if handle_fn(idx, &mut dev) != 0 || dev.is_null() {
                            continue;
                        }
                        let mut nbuf = [0u8; 96];
                        let name = if name_fn(dev, nbuf.as_mut_ptr() as *mut c_char, 95) == 0 {
                            let nul = nbuf.iter().position(|&b| b == 0).unwrap_or(nbuf.len());
                            String::from_utf8_lossy(&nbuf[..nul]).to_string()
                        } else {
                            format!("NVIDIA GPU {idx}")
                        };
                        let mut mem = NvmlMemory {
                            total: 0,
                            free: 0,
                            used: 0,
                        };
                        let _ = mem_fn(dev, &mut mem);
                        let util = util_fn.and_then(|uf| {
                            let mut u = NvmlUtilization { gpu: 0, memory: 0 };
                            if uf(dev, &mut u) == 0 {
                                Some(u.gpu)
                            } else {
                                None
                            }
                        });
                        let temp = temp_fn.and_then(|tf| {
                            let mut t: c_uint = 0;
                            if tf(dev, 0, &mut t) == 0 {
                                Some(t)
                            } else {
                                None
                            }
                        });
                        gpus.push(GpuInfo {
                            name,
                            vendor: "NVIDIA".into(),
                            dedicated_vram_mib: mem.total / (1024 * 1024),
                            free_vram_mib: Some(mem.free / (1024 * 1024)),
                            utilization_pct: util,
                            temperature_c: temp,
                            nvml_available: true,
                        });
                    }
                }
                if let Some(sh) = shutdown {
                    let sh_fn: NvmlShutdownFn = std::mem::transmute(sh);
                    let _ = sh_fn();
                }
            }
        }
        let _ = FreeLibrary(lib);
        gpus
    }
}

#[cfg(windows)]
fn query_dxgi_gpus() -> Vec<GpuInfo> {
    use std::ffi::c_void;
    use windows::core::{s, w, GUID, HRESULT};
    use windows::Win32::Foundation::FreeLibrary;
    use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};

    #[repr(C)]
    struct DxgiAdapterDesc1 {
        description: [u16; 128],
        vendor_id: u32,
        device_id: u32,
        sub_sys_id: u32,
        revision: u32,
        dedicated_video_memory: usize,
        dedicated_system_memory: usize,
        shared_system_memory: usize,
        adapter_luid_low: u32,
        adapter_luid_high: i32,
        flags: u32,
    }

    #[repr(C)]
    struct IDXGIFactory1Vtbl {
        // IUnknown (3) + IDXGIObject (4) + IDXGIFactory (5) = 12 slots before EnumAdapters1
        pad: [*const c_void; 12],
        enum_adapters1: unsafe extern "system" fn(*mut c_void, u32, *mut *mut c_void) -> HRESULT,
    }
    #[repr(C)]
    struct IDXGIAdapter1Vtbl {
        // IUnknown (3) + IDXGIObject (4) + IDXGIAdapter (3) = 10 slots before GetDesc1
        release_pad: [*const c_void; 2],
        release: unsafe extern "system" fn(*mut c_void) -> u32,
        pad2: [*const c_void; 7],
        get_desc1: unsafe extern "system" fn(*mut c_void, *mut DxgiAdapterDesc1) -> HRESULT,
    }

    type CreateDxgiFactory1Fn = unsafe extern "system" fn(*const GUID, *mut *mut c_void) -> HRESULT;

    const IID_IDXGI_FACTORY1: GUID = GUID::from_u128(0x770aae78_f26f_4dba_a829_253c83d1b387);
    const DXGI_ADAPTER_FLAG_SOFTWARE: u32 = 2;

    unsafe {
        let Ok(lib) = LoadLibraryW(w!("dxgi.dll")) else {
            return Vec::new();
        };
        let mut gpus = Vec::new();
        if let Some(proc) = GetProcAddress(lib, s!("CreateDXGIFactory1")) {
            let create_fn: CreateDxgiFactory1Fn = std::mem::transmute(proc);
            let mut factory: *mut c_void = std::ptr::null_mut();
            if create_fn(&IID_IDXGI_FACTORY1, &mut factory).is_ok() && !factory.is_null() {
                let f_vtbl = &**(factory as *const *const IDXGIFactory1Vtbl);
                for idx in 0..8u32 {
                    let mut adapter: *mut c_void = std::ptr::null_mut();
                    if (f_vtbl.enum_adapters1)(factory, idx, &mut adapter).is_err()
                        || adapter.is_null()
                    {
                        break;
                    }
                    let a_vtbl = &**(adapter as *const *const IDXGIAdapter1Vtbl);
                    let mut desc = std::mem::zeroed::<DxgiAdapterDesc1>();
                    if (a_vtbl.get_desc1)(adapter, &mut desc).is_ok()
                        && (desc.flags & DXGI_ADAPTER_FLAG_SOFTWARE) == 0
                    {
                        let len = desc
                            .description
                            .iter()
                            .position(|&c| c == 0)
                            .unwrap_or(desc.description.len());
                        let name = String::from_utf16_lossy(&desc.description[..len]);
                        let vendor = match desc.vendor_id {
                            0x10DE => "NVIDIA",
                            0x1002 | 0x1022 => "AMD",
                            0x8086 => "Intel",
                            _ => "Other",
                        }
                        .to_string();
                        gpus.push(GpuInfo {
                            name,
                            vendor,
                            dedicated_vram_mib: (desc.dedicated_video_memory / (1024 * 1024))
                                as u64,
                            free_vram_mib: None,
                            utilization_pct: None,
                            temperature_c: None,
                            nvml_available: false,
                        });
                    }
                    let _ = (a_vtbl.release)(adapter);
                }
                let unk_vtbl = &**(factory as *const *const IDXGIAdapter1Vtbl);
                let _ = (unk_vtbl.release)(factory);
            }
        }
        let _ = FreeLibrary(lib);
        gpus
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hardware_detection_and_adaptive_throttling() {
        let hw = HardwareProfile::detect();
        assert!(hw.logical_cpus >= 1);
        #[cfg(windows)]
        {
            assert!(hw.total_ram_bytes > 1024 * 1024 * 1024);
        }

        // Simulate idle 16-thread 32GB RTX 3070 host vs active Blender creative workload.
        let sim = HardwareProfile {
            os: "windows",
            arch: "x86_64",
            logical_cpus: 16,
            total_ram_bytes: 32 * 1024 * 1024 * 1024,
            avail_ram_bytes: 20 * 1024 * 1024 * 1024,
            on_battery: false,
            power_saver: false,
            gpus: vec![GpuInfo {
                name: "NVIDIA GeForce RTX 3070".into(),
                vendor: "NVIDIA".into(),
                dedicated_vram_mib: 8192,
                free_vram_mib: Some(7200),
                utilization_pct: Some(5),
                temperature_c: Some(48),
                nvml_available: true,
            }],
        };
        let idle_budget = sim.recommend_budget(&[]);
        assert_eq!(idle_budget.max_total_workers, 8);
        assert!(idle_budget.allow_local_gpu_inference);
        assert!(idle_budget.throttled_reason.is_none());

        let busy_budget = sim.recommend_budget(&["blender.exe".to_string()]);
        assert!(busy_budget.max_total_workers <= 4);
        assert!(!busy_budget.allow_local_gpu_inference);
        assert!(busy_budget
            .throttled_reason
            .as_deref()
            .unwrap_or("")
            .contains("blender.exe"));
    }
}
