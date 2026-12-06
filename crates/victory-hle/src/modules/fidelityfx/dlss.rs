//! `VICTORY_DLSS`: AMD FidelityFX's API answered here, without AMD's files,
//! and each upscaling the title dispatches done by NVIDIA DLSS
//! (`victory_gpu::dlss`) on the title's command list.
//!
//! What the title asks of the API besides the upscaling is answered as AMD's
//! upscaler answers it (the SDK's `ffx_upscale.h` and FSR's formulas): the
//! render size of a quality mode, the camera jitter's phase count and
//! offsets (Halton 2, 3), the memory used (none), versions. Its contexts
//! are records of their creation flags and largest sizes.

use std::collections::BTreeMap;
use std::ffi::{c_char, c_void};
use std::sync::Mutex;

use victory_gpu::dlss::{self, plan};
use victory_gpu::object::Object;

use super::{
    CREATE_UPSCALE, CreateUpscale, DISPATCH_UPSCALE, DispatchUpscale, GET_PROVIDER_VERSION,
    GET_RENDER_RESOLUTION, GET_VERSIONS, GetVersions, Header, MEMORY_USAGE_WITH_DEVICE,
    NO_PROVIDER, OK, PARAMETER, ProviderVersion, UNKNOWN_TYPE, dispatch_output, host_state,
};

const GET_UPSCALE_RATIO: u64 = 0x1_0002;
const GET_JITTER_PHASE_COUNT: u64 = 0x1_0004;
const GET_JITTER_OFFSET: u64 = 0x1_0005;
const GET_GPU_MEMORY: u64 = 0x1_0008;
/// The one version offered.
const VERSION_ID: u64 = 0xd155_0001;
const VERSION_NAME: &std::ffi::CStr = c"4.1.0 (DLSS)";

#[repr(C)]
struct UpscaleRatio {
    header: Header,
    quality: u32,
    out: *mut f32,
}

#[repr(C)]
struct RenderResolution {
    header: Header,
    display: [u32; 2],
    quality: u32,
    out_width: *mut u32,
    out_height: *mut u32,
}

#[repr(C)]
struct JitterPhaseCount {
    header: Header,
    render_width: u32,
    display_width: u32,
    out: *mut i32,
}

#[repr(C)]
struct JitterOffset {
    header: Header,
    index: i32,
    phase_count: i32,
    out_x: *mut f32,
    out_y: *mut f32,
}

#[repr(C)]
struct GpuMemory {
    header: Header,
    usage: *mut [u64; 2],
}

const _: () = assert!(size_of::<RenderResolution>() == 0x30);
const _: () = assert!(size_of::<JitterOffset>() == 0x28);

struct Context {
    flags: u32,
    max_render: [u32; 2],
    max_output: [u32; 2],
    /// Upscalings recorded so far (Streamline's frame index).
    frames: u64,
}

/// By the address handed to the title as its context.
static CONTEXTS: Mutex<BTreeMap<usize, Context>> = Mutex::new(BTreeMap::new());

macro_rules! once {
    ($level:ident, $($arg:tt)*) => {{
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| tracing::$level!($($arg)*));
    }};
}

/// FidelityFX's ratio of output to render size for a quality mode (native
/// AA, quality, balanced, performance, ultra performance).
fn ratio(quality: u32) -> f32 {
    match quality {
        0 => 1.0,
        1 => 1.5,
        2 => 1.7,
        3 => 2.0,
        _ => 3.0,
    }
}

/// FSR's phase count: 8 times the area ratio, at least 1.
fn phase_count(render_width: u32, display_width: u32) -> i32 {
    let r = display_width as f32 / render_width.max(1) as f32;
    ((8.0 * r * r) as i32).max(1)
}

fn halton(mut index: i32, base: i32) -> f32 {
    let (mut f, mut result) = (1.0f32, 0.0f32);
    while index > 0 {
        f /= base as f32;
        result += f * (index % base) as f32;
        index /= base;
    }
    result
}

/// FSR's offset for frame `index` of `count` phases, in render pixels.
fn jitter(index: i32, count: i32) -> [f32; 2] {
    let count = count.max(1);
    let i = index.rem_euclid(count) + 1;
    [halton(i, 2) - 0.5, halton(i, 3) - 0.5]
}

pub(super) fn create(context: *mut *mut c_void, desc: *mut Header) -> u32 {
    if context.is_null() || desc.is_null() {
        return PARAMETER;
    }
    // SAFETY: the title passes a chain of descriptions.
    let kind = unsafe { (*desc).kind };
    if kind != CREATE_UPSCALE {
        once!(warn, kind = format_args!("{kind:#x}"), "FidelityFX (DLSS): only the upscaler is served; another effect was refused");
        return NO_PROVIDER;
    }
    // SAFETY: an upscaler description, by its type.
    let create = unsafe { desc.cast::<CreateUpscale>().read() };
    // An address of our own, unique while the context lives.
    let handle = Box::into_raw(Box::new(0u64)) as usize;
    CONTEXTS.lock().unwrap_or_else(|e| e.into_inner()).insert(
        handle,
        Context { flags: create.flags, max_render: create.max_render, max_output: create.max_output, frames: 0 },
    );
    // SAFETY: the title's slot for the context.
    unsafe { *context = handle as *mut c_void };
    tracing::info!(
        render = ?create.max_render,
        output = ?create.max_output,
        flags = format_args!("{:#x}", create.flags),
        dlss_ready = dlss::ready(),
        "FidelityFX (DLSS): upscaler context"
    );
    OK
}

pub(super) fn destroy(context: *mut *mut c_void) -> u32 {
    if context.is_null() {
        return PARAMETER;
    }
    // SAFETY: the title passes its context.
    let handle = unsafe { *context } as usize;
    if CONTEXTS.lock().unwrap_or_else(|e| e.into_inner()).remove(&handle).is_none() {
        return PARAMETER;
    }
    // The title's frames may still be on the card; DLSS keeps its own
    // resources (per viewport) for the next context.
    // SAFETY: our own box, made by `create`.
    drop(unsafe { Box::from_raw(handle as *mut u64) });
    // SAFETY: as above.
    unsafe { *context = std::ptr::null_mut() };
    OK
}

pub(super) fn query(context: *mut *mut c_void, desc: *mut Header) -> u32 {
    if desc.is_null() {
        return PARAMETER;
    }
    // SAFETY: the title passes a description; each is read by its type.
    unsafe {
        match (*desc).kind {
            GET_VERSIONS => {
                let q = &*desc.cast::<GetVersions>();
                if q.count.is_null() {
                    return PARAMETER;
                }
                if !q.ids.is_null() && *q.count >= 1 {
                    *q.ids = VERSION_ID;
                }
                if !q.names.is_null() && *q.count >= 1 {
                    *q.names = VERSION_NAME.as_ptr();
                }
                *q.count = 1;
                OK
            }
            GET_PROVIDER_VERSION => {
                let q = &mut *desc.cast::<ProviderVersion>();
                q.id = VERSION_ID;
                q.name = VERSION_NAME.as_ptr() as *const c_char;
                OK
            }
            GET_UPSCALE_RATIO => {
                let q = &*desc.cast::<UpscaleRatio>();
                if q.out.is_null() {
                    return PARAMETER;
                }
                *q.out = ratio(q.quality);
                OK
            }
            GET_RENDER_RESOLUTION => {
                let q = &*desc.cast::<RenderResolution>();
                let r = ratio(q.quality);
                let size = q.display.map(|d| (d as f32 / r) as u32);
                once!(info, display = ?q.display, quality = q.quality, ?size, "FidelityFX (DLSS): the title asked for a render size");
                if !q.out_width.is_null() {
                    *q.out_width = size[0];
                }
                if !q.out_height.is_null() {
                    *q.out_height = size[1];
                }
                OK
            }
            GET_JITTER_PHASE_COUNT => {
                let q = &*desc.cast::<JitterPhaseCount>();
                if q.out.is_null() {
                    return PARAMETER;
                }
                *q.out = phase_count(q.render_width, q.display_width);
                once!(info, render_width = q.render_width, display_width = q.display_width, count = *q.out, "FidelityFX (DLSS): jitter phase count");
                OK
            }
            GET_JITTER_OFFSET => {
                let q = &*desc.cast::<JitterOffset>();
                let [x, y] = jitter(q.index, q.phase_count);
                if !q.out_x.is_null() {
                    *q.out_x = x;
                }
                if !q.out_y.is_null() {
                    *q.out_y = y;
                }
                OK
            }
            GET_GPU_MEMORY => {
                let q = &*desc.cast::<GpuMemory>();
                if !q.usage.is_null() {
                    *q.usage = [0, 0];
                }
                OK
            }
            MEMORY_USAGE_WITH_DEVICE => {
                let q = &*desc.cast::<super::MemoryUsageWithDevice>();
                if !q.usage.is_null() {
                    *q.usage.cast::<[u64; 2]>() = [0, 0];
                }
                OK
            }
            kind => {
                let _ = context;
                once!(warn, kind = format_args!("{kind:#x}"), "FidelityFX (DLSS): a query not answered");
                UNKNOWN_TYPE
            }
        }
    }
}

pub(super) fn dispatch(context: *mut *mut c_void, desc: *mut Header) -> u32 {
    if desc.is_null() || context.is_null() {
        return PARAMETER;
    }
    // SAFETY: the title passes a description.
    if unsafe { (*desc).kind } != DISPATCH_UPSCALE {
        once!(warn, "FidelityFX (DLSS): only upscaling is served; a dispatch was refused");
        return UNKNOWN_TYPE;
    }
    // SAFETY: an upscaling, by its type.
    let d = unsafe { desc.cast::<DispatchUpscale>().read() };
    if let Some(index) = [0, 1, 2, 6].into_iter().find(|&i| d.resources[i].resource.is_null()) {
        once!(warn, index, "FidelityFX (DLSS): a dispatch is missing a required texture");
        return PARAMETER;
    }
    // SAFETY: the title's context slot.
    let handle = unsafe { *context } as usize;
    let mut contexts = CONTEXTS.lock().unwrap_or_else(|e| e.into_inner());
    let Some(ctx) = contexts.get_mut(&handle) else {
        once!(warn, "FidelityFX (DLSS): a dispatch named an unknown context");
        return PARAMETER;
    };
    let Some(output) = dispatch_output(d.render_size, d.upscale_size, ctx.max_render, ctx.max_output) else {
        once!(warn, render = ?d.render_size, output = ?d.upscale_size, "FidelityFX (DLSS): dispatch sizes outside the context's");
        return PARAMETER;
    };
    if !dlss::ready() {
        once!(error, "FidelityFX (DLSS): DLSS is not ready (see the log's DLSS lines); the title's upscalings do not run");
        return PARAMETER;
    }
    let settings = |i: usize| d.settings[i];
    let f = |i: usize| f32::from_bits(settings(i));
    // settings: sharpening, sharpness, frame time, pre-exposure, reset,
    // near, far, vertical field of view, metres per unit, flags.
    let camera = plan::Camera {
        jitter: d.jitter,
        motion_scale: d.motion_scale,
        render: d.render_size,
        output,
        near: f(5),
        far: f(6),
        fov_y: f(7),
        reset: settings(4) & 0xff != 0,
        flags: ctx.flags,
    };
    let pre_exposure = f(3);
    let frame = ctx.frames;
    ctx.frames += 1;
    let reactive = dlss::asked().is_some_and(|a| a.reactive);
    let list = d.list.cast::<Object>().cast_const();
    let resources = d.resources;
    let first = frame == 0;
    let done = victory_gpu::external::record(list, |rec| {
        let mut textures: [Option<(windows::Win32::Graphics::Direct3D12::ID3D12Resource, u32)>; 7] =
            Default::default();
        for (i, r) in resources.iter().enumerate() {
            let used = matches!(i, dlss::COLOUR | dlss::DEPTH | dlss::MOTION | dlss::EXPOSURE | dlss::OUTPUT)
                || (i == dlss::REACTIVE && reactive);
            if r.resource.is_null() || !used {
                continue;
            }
            let object = r.resource.cast::<Object>();
            if i != dlss::OUTPUT && rec.prepare_input(object).is_none() {
                return Err(format!("input {i} could not be prepared"));
            }
            let Some(wanted) = host_state(r.state) else {
                return Err(format!("resource {i} in state {:#x}", r.state));
            };
            let Some((texture, state)) = rec.texture(object, wanted) else {
                return Err(format!("resource {i} has no host texture"));
            };
            textures[i] = Some((texture, state));
        }
        if first {
            tracing::info!(
                render = ?camera.render,
                output = ?camera.output,
                jitter = ?camera.jitter,
                motion_scale = ?camera.motion_scale,
                near = camera.near,
                far = camera.far,
                fov_y = camera.fov_y,
                flags = format_args!("{:#x}", camera.flags),
                pre_exposure,
                formats = ?textures.iter().map(|t| t.as_ref().map(|(t, s)| {
                    // SAFETY: a live texture.
                    let desc = unsafe { t.GetDesc() };
                    (desc.Format.0, desc.Width, desc.Height, *s)
                })).collect::<Vec<_>>(),
                "FidelityFX (DLSS): the title's first upscaling (format, width, height, state)"
            );
        }
        dlss::evaluate(rec.commands(), &textures, &camera, pre_exposure, frame)?;
        victory_gpu::external::output_written(resources[dlss::OUTPUT].resource.cast::<Object>());
        Ok(())
    });
    match done {
        Some(Ok(())) => OK,
        Some(Err(e)) => {
            once!(warn, "FidelityFX (DLSS): an upscaling failed: {e}");
            PARAMETER
        }
        None => {
            once!(warn, "FidelityFX (DLSS): could not record to the title's command list");
            PARAMETER
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jitter_follows_fsr() {
        assert_eq!(phase_count(1280, 2560), 32);
        assert_eq!(phase_count(1707, 2560), 17);
        assert_eq!(jitter(0, 8), [0.0, 1.0 / 3.0 - 0.5]);
        assert_eq!(jitter(8, 8), jitter(0, 8));
        assert_eq!(jitter(-1, 8), jitter(7, 8));
    }
}
