//! `VICTORY_DLSS=<mode>`: NVIDIA DLSS Super Resolution does the title's
//! FidelityFX upscaling, through NVIDIA Streamline loaded at run time.
//!
//! Ported from VIctory-SandBar (`crates/victory-gpu/src/streamline.rs`,
//! GPL-3.0-or-later), upscaling only: no frame generation, no Reflex. The
//! Streamline ABI ([`abi`]) and the sizes, modes and camera constants
//! ([`plan`]) are SandBar's files as they are.
//!
//! - [`init`] (before the host device is made): `slInit` with manual
//!   hooking: nothing of D3D12 or DXGI is hooked; Streamline sees only the
//!   device it is given and the command lists DLSS records into.
//! - [`device_made`]: `slSetD3DDevice`, then DLSS's functions.
//! - [`evaluate`]: one upscaling recorded into an open host list, from the
//!   textures the title's FidelityFX dispatch names (in the states given),
//!   with constants from the dispatch's camera. `victory_hle`'s FidelityFX
//!   module calls it in place of an upscaler of AMD's.
//!
//! `VICTORY_STREAMLINE_DIR`: the folder of `sl.interposer.dll`, its plugins
//! and `nvngx_dlss.dll`. `VICTORY_DLSS_PRESET`: the model (`plan::preset`;
//! default `auto`). Anything missing leaves DLSS off, said in the log; the
//! title's upscaling then fails (no upscaler of AMD's is loaded with it).

#![allow(clippy::not_unsafe_ptr_arg_deref)]

pub mod abi;
pub mod plan;

use std::ffi::{CStr, c_char, c_void};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::*;
use windows::core::Interface;

const INTERPOSER: &str = "sl.interposer.dll";
/// The project id NGX is given (engine "custom", no NVIDIA application id),
/// SandBar's.
const PROJECT_ID: &CStr = c"6f0d7b2e-3a41-4c1e-9b57-2d8e4f1a9c30";
const ENGINE_VERSION: &CStr = c"VIctory 0.1";
/// The viewport of the upscaling.
const VIEWPORT: u32 = 1;

/// The FidelityFX dispatch's resources, by index: colour, depth, motion
/// vectors, exposure, reactive mask, transparency mask, output.
pub const COLOUR: usize = 0;
pub const DEPTH: usize = 1;
pub const MOTION: usize = 2;
pub const EXPOSURE: usize = 3;
pub const REACTIVE: usize = 4;
pub const OUTPUT: usize = 6;

/// What the user asked for.
#[derive(Clone, Debug)]
pub struct Asked {
    pub mode: plan::Mode,
    pub preset: u32,
    pub dir: PathBuf,
    /// `VICTORY_DLSS_REACTIVE=1`: the title's reactive mask is given to DLSS
    /// (as its bias of the current colour). Off: the title asks FidelityFX to
    /// generate that mask, which nothing does with DLSS on.
    pub reactive: bool,
    /// `VICTORY_DLSS_JITTER`, `VICTORY_DLSS_MV`: sign or scale fixes
    /// (`plan::pair`).
    pub jitter: [f32; 2],
    pub mvec: [f32; 2],
}

/// `VICTORY_DLSS=<mode>` read once; `None` if unset, `0` or not a mode.
pub fn asked() -> Option<&'static Asked> {
    static ASKED: OnceLock<Option<Asked>> = OnceLock::new();
    ASKED
        .get_or_init(|| {
            let mode = std::env::var("VICTORY_DLSS").ok()?;
            if mode.trim().is_empty() || mode.trim() == "0" {
                return None;
            }
            let Some(mode) = plan::Mode::from_name(&mode) else {
                tracing::warn!(
                    mode,
                    "VICTORY_DLSS: expected dlaa, quality, balanced, performance or ultraperformance; DLSS stays off"
                );
                return None;
            };
            let preset = std::env::var("VICTORY_DLSS_PRESET")
                .ok()
                .map_or(Some(plan::AUTO), |p| plan::preset(&p))
                .unwrap_or(plan::AUTO);
            let dir = std::env::var_os("VICTORY_STREAMLINE_DIR")
                .map(PathBuf::from)
                .unwrap_or_default();
            Some(Asked {
                mode,
                preset,
                dir,
                reactive: std::env::var_os("VICTORY_DLSS_REACTIVE").is_some_and(|v| v == "1"),
                jitter: plan::pair(std::env::var("VICTORY_DLSS_JITTER").ok().as_deref()),
                mvec: plan::pair(std::env::var("VICTORY_DLSS_MV").ok().as_deref()),
            })
        })
        .as_ref()
}

struct Sl {
    init: abi::SlInit,
    is_feature_supported: abi::SlIsFeatureSupported,
    evaluate_feature: abi::SlEvaluateFeature,
    set_constants: abi::SlSetConstants,
    get_feature_function: abi::SlGetFeatureFunction,
    get_new_frame_token: abi::SlGetNewFrameToken,
    set_d3d_device: abi::SlSetD3DDevice,
    _library: windows_sys::Win32::Foundation::HMODULE,
}

// SAFETY: function pointers and a module handle; Streamline is free-threaded
// for these calls, which [`CALLS`] serializes anyway.
unsafe impl Send for Sl {}
// SAFETY: as above.
unsafe impl Sync for Sl {}

struct Functions {
    optimal: abi::SlDlssGetOptimalSettings,
    set_options: abi::SlDlssSetOptions,
}

static SL: OnceLock<Sl> = OnceLock::new();
static FUNCTIONS: OnceLock<Functions> = OnceLock::new();
static READY: AtomicBool = AtomicBool::new(false);

/// What the upscalings so far found: the library's optimal sizes by output
/// and mode, the last mode taken; and the evaluations serialized.
#[derive(Default)]
struct Calls {
    optimal: Vec<([u32; 2], u32, Option<[[u32; 2]; 3]>)>,
    last: Option<(u32, [u32; 2], [u32; 2])>,
}

static CALLS: Mutex<Calls> = Mutex::new(Calls {
    optimal: Vec::new(),
    last: None,
});

/// Upscalings by DLSS and failures since the last [`line`].
static DONE: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];

/// Whether DLSS is up (Streamline loaded, the device handed over, DLSS's
/// functions found).
pub fn ready() -> bool {
    READY.load(Ordering::Acquire)
}

fn wide(path: &std::path::Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    path.as_os_str().encode_wide().chain([0]).collect()
}

unsafe extern "C" fn log_message(kind: u32, message: *const c_char) {
    if message.is_null() {
        return;
    }
    // SAFETY: a NUL-terminated message for the call.
    let text = unsafe { CStr::from_ptr(message) }.to_string_lossy();
    let text = text.trim_end();
    // (Every plugin in the folder that was not asked for says so.)
    let noise = text.contains("since it is was not requested by the host");
    match kind {
        abi::LOG_ERROR => tracing::error!(target: "streamline", "{text}"),
        abi::LOG_WARN if !noise => tracing::warn!(target: "streamline", "{text}"),
        _ => tracing::debug!(target: "streamline", "{text}"),
    }
}

/// Loads Streamline and calls `slInit`, before the host device is made.
/// Says in the log why not, if not.
pub fn init() {
    let Some(asked) = asked() else {
        return;
    };
    match load_and_init(asked) {
        Ok(()) => {
            tracing::info!(
                folder = %asked.dir.display(),
                mode = asked.mode.name(),
                preset = plan::preset_name(asked.preset),
                "DLSS: Streamline loaded (manual hooking)"
            );
            preload_cuda();
        }
        Err(e) => tracing::warn!("DLSS stays off: {e}"),
    }
}

/// The title's window ([`crate::um::SPACE`]): where its memory goes.
fn regions(from: usize, highest: usize) -> impl Iterator<Item = (usize, usize, bool)> {
    use windows_sys::Win32::System::Memory::{MEM_FREE, MEMORY_BASIC_INFORMATION, VirtualQuery};
    let mut at = from;
    std::iter::from_fn(move || {
        if at > highest {
            return None;
        }
        // SAFETY: plain data, filled by the call.
        let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: `info` is an out-parameter of the right size.
        let n = unsafe {
            VirtualQuery(
                at as *const c_void,
                &mut info,
                size_of::<MEMORY_BASIC_INFORMATION>(),
            )
        };
        let start = info.BaseAddress as usize;
        let next = start.saturating_add(info.RegionSize);
        if n == 0 || info.RegionSize == 0 || next <= at {
            return None;
        }
        at = next;
        Some((start, info.RegionSize, info.State == MEM_FREE))
    })
}

/// CUDA, which NGX starts through NVAPI when DLSS starts, reserves 36 GB and
/// 16 GB for its own addressing once, when it starts (`cuInit`), at fixed
/// addresses low in the address space: inside the title's window (SandBar,
/// a debugger on `VirtualAlloc2`, 2026-12-02), where the title's large
/// heaps then no longer fit. Started here, before the title runs, with every
/// free run of the window reserved for the moment: its reservations land
/// above the window. DLSS's start then finds it started.
/// `VICTORY_CUDA_PRELOAD=0`: not.
fn preload_cuda() {
    use windows_sys::Win32::System::LibraryLoader::{
        GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
    };
    use windows_sys::Win32::System::Memory::{
        MEM_RELEASE, MEM_RESERVE, PAGE_NOACCESS, VirtualAlloc, VirtualFree,
    };
    if std::env::var_os("VICTORY_CUDA_PRELOAD").is_some_and(|v| v == "0") {
        return;
    }
    const GRANULARITY: usize = 64 << 10;
    let started = std::time::Instant::now();
    let (lowest, highest) = (crate::um::SPACE.0, crate::um::SPACE.1 - 1);
    let free: Vec<(usize, usize)> = regions(lowest, highest)
        .filter(|r| r.2)
        .filter_map(|(start, len, _)| {
            let at = start.max(lowest).checked_add(GRANULARITY - 1)? & !(GRANULARITY - 1);
            let end = start.saturating_add(len).min(highest + 1) & !(GRANULARITY - 1);
            (end > at).then_some((at, end - at))
        })
        .collect();
    let mut held = Vec::with_capacity(free.len());
    for (at, len) in free {
        // SAFETY: address space only, at a free run just found.
        let got = unsafe { VirtualAlloc(at as *const c_void, len, MEM_RESERVE, PAGE_NOACCESS) } as usize;
        if got == at {
            held.push((at, len));
        }
    }
    let name: Vec<u16> = "nvcuda.dll".encode_utf16().chain([0]).collect();
    // SAFETY: a NUL-terminated name, System32 only. Never freed.
    let module = unsafe {
        LoadLibraryExW(
            name.as_ptr(),
            std::ptr::null_mut(),
            LOAD_LIBRARY_SEARCH_SYSTEM32,
        )
    };
    let code = if module.is_null() {
        None
    } else {
        // SAFETY: a loaded module and a NUL-terminated name.
        unsafe { GetProcAddress(module, c"cuInit".as_ptr().cast()) }.map(|f| {
            // SAFETY: `CUresult cuInit(unsigned int Flags)`, flags 0.
            let cu_init: unsafe extern "system" fn(u32) -> i32 = unsafe { std::mem::transmute(f) };
            unsafe { cu_init(0) }
        })
    };
    let gb = held.iter().map(|h| h.1).sum::<usize>() >> 30;
    for (at, _) in held {
        // SAFETY: our own reservation, nothing in it.
        unsafe { VirtualFree(at as *mut c_void, 0, MEM_RELEASE) };
    }
    tracing::info!(
        loaded = !module.is_null(),
        cu_init = ?code,
        window_held_gb = gb,
        millis = started.elapsed().as_millis() as u64,
        "DLSS: CUDA started before the title, its room above the title's window (VICTORY_CUDA_PRELOAD=0: not)"
    );
}

fn load_and_init(asked: &Asked) -> Result<(), String> {
    use windows_sys::Win32::System::LibraryLoader::{
        GetProcAddress, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR, LOAD_LIBRARY_SEARCH_SYSTEM32,
        LoadLibraryExW,
    };
    let path = std::path::absolute(asked.dir.join(INTERPOSER)).map_err(|e| e.to_string())?;
    if !path.is_file() {
        return Err(format!(
            "no {INTERPOSER} in {} (VICTORY_STREAMLINE_DIR)",
            asked.dir.display()
        ));
    }
    let file = wide(&path);
    // Its own folder and System32 only, never the current folder.
    // SAFETY: a NUL-terminated full path.
    let module = unsafe {
        LoadLibraryExW(
            file.as_ptr(),
            std::ptr::null_mut(),
            LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32,
        )
    };
    if module.is_null() {
        return Err(format!(
            "{INTERPOSER} did not load ({})",
            std::io::Error::last_os_error()
        ));
    }
    let find = |name: &CStr| {
        // SAFETY: a loaded module and a NUL-terminated name.
        unsafe { GetProcAddress(module, name.as_ptr().cast()) }
            .map(|f| f as *const c_void)
            .ok_or_else(|| format!("{INTERPOSER} has no {}", name.to_string_lossy()))
    };
    macro_rules! get {
        ($name:literal, $t:ty) => {
            // SAFETY: the export of that name has the header's signature.
            unsafe { std::mem::transmute::<*const c_void, $t>(find($name)?) }
        };
    }
    let sl = Sl {
        init: get!(c"slInit", abi::SlInit),
        is_feature_supported: get!(c"slIsFeatureSupported", abi::SlIsFeatureSupported),
        evaluate_feature: get!(c"slEvaluateFeature", abi::SlEvaluateFeature),
        set_constants: get!(c"slSetConstants", abi::SlSetConstants),
        get_feature_function: get!(c"slGetFeatureFunction", abi::SlGetFeatureFunction),
        get_new_frame_token: get!(c"slGetNewFrameToken", abi::SlGetNewFrameToken),
        set_d3d_device: get!(c"slSetD3DDevice", abi::SlSetD3DDevice),
        _library: module,
    };
    let sl = SL.get_or_init(|| sl);
    // Kept for the process: Streamline keeps pointers to what it is given.
    let dir: &'static [u16] = Box::leak(wide(&asked.dir).into_boxed_slice());
    let paths: &'static [*const u16] = Box::leak(Box::new([dir.as_ptr()]));
    let features: &'static [u32] = &[abi::FEATURE_DLSS];
    let preferences = abi::Preferences {
        base: abi::BaseStructure::new(abi::PREFERENCES, 1),
        show_console: false,
        log_level: abi::LOG_DEFAULT,
        paths_to_plugins: paths.as_ptr(),
        num_paths_to_plugins: 1,
        path_to_logs_and_data: std::ptr::null(),
        allocate_callback: std::ptr::null(),
        release_callback: std::ptr::null(),
        log_message_callback: Some(log_message),
        // No downloads (OTA): only what is in the folder runs.
        flags: abi::DISABLE_CL_STATE_TRACKING
            | abi::DISABLE_DEBUG_TEXT
            | abi::USE_MANUAL_HOOKING
            | abi::USE_FRAME_BASED_RESOURCE_TAGGING,
        features_to_load: features.as_ptr(),
        num_features_to_load: features.len() as u32,
        application_id: 0,
        engine: abi::ENGINE_CUSTOM,
        engine_version: ENGINE_VERSION.as_ptr(),
        project_id: PROJECT_ID.as_ptr(),
        render_api: abi::RENDER_API_D3D12,
    };
    // SAFETY: a filled preferences structure; the library copies what it keeps.
    let code = unsafe { (sl.init)(&preferences, abi::SDK_VERSION) };
    if code != abi::RESULT_OK {
        return Err(format!(
            "slInit failed: {} ({code})",
            abi::result_name(code)
        ));
    }
    Ok(())
}

/// The host device is made: Streamline is given it (`slSetD3DDevice`) and
/// DLSS's functions are fetched.
pub(crate) fn device_made(device: &ID3D12Device) {
    let Some(sl) = SL.get() else {
        return;
    };
    // SAFETY: plain query of a live device.
    let luid = unsafe { device.GetAdapterLuid() };
    let info = abi::AdapterInfo {
        base: abi::BaseStructure::new(abi::ADAPTER_INFO, 1),
        device_luid: std::ptr::from_ref(&luid).cast(),
        device_luid_size: size_of_val(&luid) as u32,
        vk_physical_device: std::ptr::null_mut(),
    };
    // SAFETY: an adapter description that lives through the call.
    let code = unsafe { (sl.is_feature_supported)(abi::FEATURE_DLSS, &info) };
    if code != abi::RESULT_OK {
        tracing::warn!(
            "DLSS stays off: not supported on this GPU: {} ({code})",
            abi::result_name(code)
        );
        return;
    }
    // SAFETY: the native device.
    let code = unsafe { (sl.set_d3d_device)(device.as_raw()) };
    if code != abi::RESULT_OK {
        tracing::warn!(
            "DLSS stays off: slSetD3DDevice failed: {} ({code})",
            abi::result_name(code)
        );
        return;
    }
    let function = |name: &CStr| -> Option<*mut c_void> {
        let mut f = std::ptr::null_mut();
        // SAFETY: a NUL-terminated name and an out pointer.
        let code = unsafe { (sl.get_feature_function)(abi::FEATURE_DLSS, name.as_ptr(), &mut f) };
        if code != abi::RESULT_OK || f.is_null() {
            tracing::warn!(
                "DLSS stays off: no {} ({}, {code})",
                name.to_string_lossy(),
                abi::result_name(code)
            );
            return None;
        }
        Some(f)
    };
    let (Some(optimal), Some(set_options)) = (
        function(c"slDLSSGetOptimalSettings"),
        function(c"slDLSSSetOptions"),
    ) else {
        return;
    };
    // SAFETY: the functions of those names have the header's signatures.
    let functions = unsafe {
        Functions {
            optimal: std::mem::transmute::<*mut c_void, abi::SlDlssGetOptimalSettings>(optimal),
            set_options: std::mem::transmute::<*mut c_void, abi::SlDlssSetOptions>(set_options),
        }
    };
    if FUNCTIONS.set(functions).is_ok() {
        READY.store(true, Ordering::Release);
        tracing::info!("DLSS: the host device handed to Streamline; DLSS Super Resolution is ready");
    }
}

/// The render size DLSS's mode `mode` asks for at `output` (the title is
/// patched to render at the mode's ratio; this is for its queries).
pub fn render_size(mode: plan::Mode, output: [u32; 2]) -> [u32; 2] {
    mode.render_size(output)
}

/// One upscaling recorded into `list` (open): `textures` by the FidelityFX
/// dispatch's indices ([`COLOUR`] ...), each a host texture in the host
/// state given; `camera` from the dispatch; `frame` counts the upscalings.
pub fn evaluate(
    list: &ID3D12GraphicsCommandList,
    textures: &[Option<(ID3D12Resource, u32)>; 7],
    camera: &plan::Camera,
    pre_exposure: f32,
    frame: u64,
) -> Result<(), String> {
    let done = evaluate_inner(list, textures, camera, pre_exposure, frame);
    DONE[usize::from(done.is_err())].fetch_add(1, Ordering::Relaxed);
    done
}

fn evaluate_inner(
    list: &ID3D12GraphicsCommandList,
    textures: &[Option<(ID3D12Resource, u32)>; 7],
    camera: &plan::Camera,
    pre_exposure: f32,
    frame: u64,
) -> Result<(), String> {
    let (Some(asked), Some(sl), Some(functions)) = (asked(), SL.get(), FUNCTIONS.get()) else {
        return Err("DLSS is not ready".into());
    };
    // `VICTORY_DLSS_SKIP=1` (a measurement, the picture is wrong): everything
    // but the evaluation, to tell DLSS's own cost from the title's path.
    static SKIP: OnceLock<bool> = OnceLock::new();
    if *SKIP.get_or_init(|| std::env::var_os("VICTORY_DLSS_SKIP").is_some_and(|v| v == "1")) {
        return Ok(());
    }
    let camera = camera.planes_in_order();
    let mut calls = CALLS.lock().unwrap_or_else(|e| e.into_inner());
    let output = camera.output;
    let render = camera.render;
    let mut answered = |mode: u32| -> Option<[[u32; 2]; 3]> {
        if let Some(&(_, _, sizes)) = calls.optimal.iter().find(|(o, m, _)| *o == output && *m == mode) {
            return sizes;
        }
        let options = abi::DlssOptions::new(mode, output, plan::resolve(asked.preset, mode));
        let mut settings = abi::DlssOptimalSettings::default();
        // SAFETY: filled options and a structure to fill.
        let code = unsafe { (functions.optimal)(&options, &mut settings) };
        tracing::info!(
            mode = plan::sl_mode_name(mode),
            ?output,
            code,
            width = settings.optimal_render_width,
            height = settings.optimal_render_height,
            min = ?[settings.render_width_min, settings.render_height_min],
            max = ?[settings.render_width_max, settings.render_height_max],
            "DLSS: slDLSSGetOptimalSettings"
        );
        let sizes = (code == abi::RESULT_OK && settings.optimal_render_width > 0).then_some([
            [settings.optimal_render_width, settings.optimal_render_height],
            [settings.render_width_min, settings.render_height_min],
            [settings.render_width_max, settings.render_height_max],
        ]);
        calls.optimal.push((output, mode, sizes));
        sizes
    };
    // The optimal size, or the largest the mode takes where the scene is
    // larger than optimal but within the mode's range (SandBar: a driver-side
    // override answers every mode with one size).
    let sizes: Vec<(u32, Option<[u32; 2]>)> = plan::MODES
        .iter()
        .map(|&m| {
            let size = answered(m).map(|[opt, min, max]| {
                let smaller = opt[0] < render[0] || opt[1] < render[1];
                let held = min[0] <= render[0]
                    && min[1] <= render[1]
                    && max[0] >= render[0]
                    && max[1] >= render[1];
                if smaller && held { max } else { opt }
            });
            (m, size)
        })
        .collect();
    let optimal_of = |m: u32| sizes.iter().find(|s| s.0 == m).and_then(|s| s.1);
    let Some(mode) = plan::pick_mode(render, output, optimal_of) else {
        return Err(format!(
            "no DLSS mode takes a {render:?} render for a {output:?} output"
        ));
    };
    let mut options = abi::DlssOptions::new(mode, output, plan::resolve(asked.preset, mode));
    options.pre_exposure = if pre_exposure > 0.0 { pre_exposure } else { 1.0 };
    options.color_buffers_hdr = abi::boolean(camera.flags & plan::FFX_HIGH_DYNAMIC_RANGE != 0);
    options.use_auto_exposure = abi::boolean(textures[EXPOSURE].is_none());
    let viewport = abi::ViewportHandle::new(VIEWPORT);
    // SAFETY: filled options for our viewport.
    let code = unsafe { (functions.set_options)(&viewport, &options) };
    if code != abi::RESULT_OK {
        return Err(format!(
            "slDLSSSetOptions: {} ({code})",
            abi::result_name(code)
        ));
    }
    if calls.last != Some((mode, render, output)) {
        calls.last = Some((mode, render, output));
        tracing::info!(
            mode = plan::sl_mode_name(mode),
            ?render,
            ?output,
            preset = plan::preset_name(plan::resolve(asked.preset, mode)),
            hdr = camera.flags & plan::FFX_HIGH_DYNAMIC_RANGE != 0,
            exposure = textures[EXPOSURE].is_some(),
            "DLSS: upscaling"
        );
    }
    let mut token = std::ptr::null_mut();
    let index = frame as u32;
    // SAFETY: an out pointer and an index.
    let code = unsafe { (sl.get_new_frame_token)(&mut token, &index) };
    if code != abi::RESULT_OK || token.is_null() {
        return Err("no frame token".into());
    }
    let constants = camera.constants(asked.jitter, asked.mvec);
    // SAFETY: constants for this frame and viewport.
    let code = unsafe { (sl.set_constants)(&constants, token, &viewport) };
    if code != abi::RESULT_OK {
        return Err(format!(
            "slSetConstants: {} ({code})",
            abi::result_name(code)
        ));
    }
    let mut kinds = vec![
        (COLOUR, abi::BUFFER_SCALING_INPUT_COLOR, render),
        (DEPTH, abi::BUFFER_DEPTH, render),
        (MOTION, abi::BUFFER_MOTION_VECTORS, camera.motion_size()),
        (EXPOSURE, abi::BUFFER_EXPOSURE, [1, 1]),
        (OUTPUT, abi::BUFFER_SCALING_OUTPUT_COLOR, output),
    ];
    if asked.reactive {
        kinds.push((REACTIVE, abi::BUFFER_BIAS_CURRENT_COLOR_HINT, render));
    }
    let mut resources: Vec<(abi::Resource, u32, [u32; 2])> = kinds
        .iter()
        .filter_map(|&(i, kind, size)| {
            textures[i]
                .as_ref()
                .map(|(t, state)| (abi::Resource::texture(t.as_raw(), *state), kind, size))
        })
        .collect();
    let mut tags: Vec<abi::ResourceTag> = resources
        .iter_mut()
        .map(|(r, kind, size)| {
            abi::ResourceTag::new(r, *kind, abi::VALID_UNTIL_EVALUATE, abi::Extent::sized(*size))
        })
        .collect();
    let mut inputs: Vec<*const abi::BaseStructure> = vec![std::ptr::from_ref(&viewport.base)];
    inputs.extend(tags.iter_mut().map(|t| std::ptr::from_ref(&t.base)));
    // SAFETY: an open command list; inputs that live through the call.
    let code = unsafe {
        (sl.evaluate_feature)(
            abi::FEATURE_DLSS,
            token,
            inputs.as_ptr(),
            inputs.len() as u32,
            list.as_raw(),
        )
    };
    // 39: over the card's memory budget, a warning (the evaluation ran).
    if code != abi::RESULT_OK && code != OUT_OF_VRAM {
        return Err(format!(
            "slEvaluateFeature: {} ({code})",
            abi::result_name(code)
        ));
    }
    Ok(())
}

/// `sl::Result::eWarnOutOfVRAM`: the evaluation went through, the card's
/// memory past its budget (SandBar's `evaluated`).
const OUT_OF_VRAM: i32 = 39;

/// The frame-rate line's: upscalings by DLSS and failed ones, per frame.
pub(crate) fn line(frames: f64) {
    if !ready() {
        return;
    }
    let [ok, failed] = [0, 1].map(|i| DONE[i].swap(0, Ordering::Relaxed) as f64 / frames);
    tracing::info!("DLSS per frame: {ok:.2} upscalings, {failed:.2} failed");
}
