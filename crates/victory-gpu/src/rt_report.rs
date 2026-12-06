//! What the title asks of the console's ray-tracing structure builder
//! (`XboxBvhBuilder.dll`), counted (`VICTORY_HOST_RT=report`, off by
//! default; `=1` counts as well, see [`crate::host_rt`]): the first step
//! towards host ray-tracing structures, which changes nothing. Every call still goes to the DLL; the four imports the
//! title calls it by are bound to wrappers (`victory_hle::modules::bvh`) that
//! hand what the call names to this module first.
//!
//! Counted, and logged every 10 s:
//! - the calls by kind (prebuild of a top or a bottom level, build,
//!   rehydrate, copy by mode) and the structures they name (updates, top
//!   levels and their instances);
//! - the bottom levels' geometries: how many, their triangles, their index
//!   and vertex formats, procedural ones, ones with a transform;
//! - the sizes: the DLL's answer to each prebuild against the host device's
//!   answer for the same inputs, as the host would build them (the packed
//!   16-bit indices, format 53, as 16-bit indices; the quantised positions,
//!   format 16, as three floats; after larp's `describe`, GPL-3, the same
//!   executable); and the same for every structure built or rehydrated, by
//!   its destination (a later one at the same address takes its place, so
//!   the sums are of what stands at those addresses; an update of one that
//!   stands is counted, not sized or read again);
//! - where the structures lie: the title memory views (`crate::um`) the
//!   builds' and copies' destinations lie in (the title's structure memory),
//!   with the span the builds take in them, and those of the rehydrates'
//!   (streamed memory);
//! - the programs that test rays against structure nodes, by hash, the
//!   first time a list binds them, and how often they are dispatched;
//! - whether anything writes the view the builds' destinations lie in:
//!   from the first build, every 10 s, a look at the start of each 64 KiB
//!   of it ([`sample`]).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use windows::Win32::Graphics::Direct3D12::{
    D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS,
    D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS_0, D3D12_ELEMENTS_LAYOUT_ARRAY,
    D3D12_FEATURE_D3D12_OPTIONS5, D3D12_FEATURE_DATA_D3D12_OPTIONS5,
    D3D12_GPU_VIRTUAL_ADDRESS_AND_STRIDE, D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAGS,
    D3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO,
    D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_BOTTOM_LEVEL,
    D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_TOP_LEVEL, D3D12_RAYTRACING_GEOMETRY_DESC,
    D3D12_RAYTRACING_GEOMETRY_DESC_0, D3D12_RAYTRACING_GEOMETRY_FLAGS,
    D3D12_RAYTRACING_GEOMETRY_TRIANGLES_DESC, D3D12_RAYTRACING_GEOMETRY_TYPE_TRIANGLES,
    ID3D12Device5,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_R16_UINT, DXGI_FORMAT_R32G32B32_FLOAT, DXGI_FORMAT_UNKNOWN,
};
use windows::core::Interface;

/// `VICTORY_HOST_RT`: unset, empty or `0` off; `report` counts; `1` counts
/// and has the host build bottom levels as well ([`crate::host_rt`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Off,
    Report,
    Build,
}

fn mode() -> Mode {
    static MODE: std::sync::OnceLock<Mode> = std::sync::OnceLock::new();
    *MODE.get_or_init(|| {
        let mut m = parse(std::env::var("VICTORY_HOST_RT").ok().as_deref());
        if m == Mode::Build && std::env::var_os("VICTORY_BVH_BUILDER").is_some_and(|v| v == "1") {
            tracing::warn!("host ray tracing: VICTORY_HOST_RT=1 is not for runs with VICTORY_BVH_BUILDER=1; only counting");
            m = Mode::Report;
        }
        match m {
            Mode::Off => {}
            Mode::Report => tracing::info!("host ray tracing: the builder's calls counted, all still the DLL's (VICTORY_HOST_RT=report)"),
            Mode::Build => tracing::info!("host ray tracing: the builder's calls counted, all still the DLL's, and the bottom levels built by the host as well (VICTORY_HOST_RT=1)"),
        }
        m
    })
}

/// Whether the builder's calls are counted (`report` or `1`).
pub fn on() -> bool {
    mode() != Mode::Off
}

/// Whether the host builds bottom levels as well (`1`).
pub fn builds() -> bool {
    mode() == Mode::Build
}

fn parse(spec: Option<&str>) -> Mode {
    match spec.map(str::trim) {
        None | Some("") | Some("0") => Mode::Off,
        Some("report") => Mode::Report,
        Some("1") => Mode::Build,
        Some(other) => {
            tracing::warn!(
                spec = other,
                "host ray tracing: VICTORY_HOST_RT is not 0, report or 1; off"
            );
            Mode::Off
        }
    }
}

/// The 24-byte D3D12 inputs of a structure (type, flags, count, layout,
/// pointer): a top level, its build flags (the title's bits above D3D12's
/// dropped), its count, and the title address of its descriptions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Header {
    pub(crate) top: bool,
    pub(crate) flags: u32,
    pub(crate) count: u32,
    pub(crate) descs: u64,
}

/// Why a structure would not be built by the host from its description.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Refusal {
    Unreadable,
    Layout,
    Procedural,
    IndexFormat,
    VertexFormat,
    Alignment,
}

/// Title memory the title gave the builder: read as it is, `None` at 0.
pub(crate) fn read<T: Copy>(at: u64) -> Option<T> {
    // SAFETY: an address the title passed to the builder, of descriptions it
    // has just written for the call (as the DLL reads them).
    (at != 0).then(|| unsafe { (at as *const T).read_unaligned() })
}

pub(crate) fn header(at: u64) -> Result<Header, Refusal> {
    let (Some(kind), Some(flags), Some(count), Some(layout), Some(descs)) = (
        read::<u32>(at),
        read::<u32>(at + 4),
        read::<u32>(at + 8),
        read::<u32>(at + 12),
        read::<u64>(at + 16),
    ) else {
        return Err(Refusal::Unreadable);
    };
    if count > 0 && layout != 0 {
        return Err(Refusal::Layout);
    }
    Ok(Header {
        top: kind == 0,
        flags: flags & 0x3F,
        count,
        descs,
    })
}

/// The bytes of one component of a vertex format the host builds from.
pub(crate) fn component(format: u32) -> Option<u64> {
    match format {
        6 | 16 | 24 => Some(4),
        10 | 34 | 13 | 37 | 11 | 35 => Some(2),
        28 | 31 | 49 | 51 => Some(1),
        _ => None,
    }
}

/// One geometry of a bottom level (56 bytes: type, flags, transform, index
/// format, vertex format, index count, vertex count, index buffer, vertex
/// buffer, stride), as the title gives it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Geometry {
    pub(crate) flags: u32,
    pub(crate) transform: bool,
    pub(crate) index_format: u32,
    pub(crate) vertex_format: u32,
    pub(crate) indices: u32,
    pub(crate) vertices: u32,
    pub(crate) stride: u64,
    /// Corners 0 and 2 of a packed index buffer's triangles change places
    /// (the stride's bit 15).
    pub(crate) swap: bool,
}

/// The title addresses of a geometry's transform, index buffer and vertex
/// buffer (0 for none).
pub(crate) fn buffers(g: u64) -> Option<[u64; 3]> {
    Some([
        read::<u64>(g + 8)?,
        read::<u64>(g + 32)?,
        read::<u64>(g + 40)?,
    ])
}

pub(crate) fn geometry(g: u64) -> Result<Geometry, Refusal> {
    let r = |at: u64| read::<u32>(at).ok_or(Refusal::Unreadable);
    let r64 = |at: u64| read::<u64>(at).ok_or(Refusal::Unreadable);
    if r(g)? != 0 {
        return Err(Refusal::Procedural);
    }
    Ok(Geometry {
        flags: r(g + 4)?,
        transform: r64(g + 8)? != 0,
        index_format: r(g + 16)?,
        vertex_format: r(g + 20)?,
        indices: r(g + 24)?,
        vertices: r(g + 28)?,
        // The console's stride is the low 15 bits (bit 15 swaps corners of a
        // packed index buffer's triangles).
        stride: r64(g + 48)? & 0x7FFF,
        swap: r64(g + 48)? & 0x8000 != 0,
    })
}

/// The geometry as the host would build it; no buffer is named (a prebuild
/// looks only at whether an address is null: `present` stands in).
pub(crate) fn host_geometry(g: &Geometry, present: u64) -> Result<D3D12_RAYTRACING_GEOMETRY_DESC, Refusal> {
    let comp = component(g.vertex_format).ok_or(Refusal::VertexFormat)?;
    if g.vertices > 0 && g.stride % comp != 0 {
        return Err(Refusal::Alignment);
    }
    let (vertex, stride) = if g.vertex_format == 16 {
        (DXGI_FORMAT_R32G32B32_FLOAT, 12)
    } else {
        (DXGI_FORMAT(g.vertex_format as i32), g.stride)
    };
    let (index, count) = match g.index_format {
        0 => (DXGI_FORMAT_UNKNOWN, g.indices),
        57 | 42 => (DXGI_FORMAT(g.index_format as i32), g.indices),
        53 => (DXGI_FORMAT_R16_UINT, g.indices / 3 * 3),
        _ => return Err(Refusal::IndexFormat),
    };
    let named = |yes: bool| if yes { present } else { 0 };
    Ok(D3D12_RAYTRACING_GEOMETRY_DESC {
        Type: D3D12_RAYTRACING_GEOMETRY_TYPE_TRIANGLES,
        Flags: D3D12_RAYTRACING_GEOMETRY_FLAGS(g.flags as i32 & 3),
        Anonymous: D3D12_RAYTRACING_GEOMETRY_DESC_0 {
            Triangles: D3D12_RAYTRACING_GEOMETRY_TRIANGLES_DESC {
                Transform3x4: named(g.transform),
                IndexFormat: index,
                VertexFormat: vertex,
                IndexCount: count,
                VertexCount: g.vertices,
                IndexBuffer: named(g.index_format != 0),
                VertexBuffer: D3D12_GPU_VIRTUAL_ADDRESS_AND_STRIDE {
                    StartAddress: named(g.vertices > 0),
                    StrideInBytes: stride,
                },
            },
        },
    })
}

fn triangles(g: &Geometry) -> u64 {
    u64::from(if g.index_format == 0 {
        g.vertices
    } else {
        g.indices
    }) / 3
}

/// Geometries of one bottom level read at most.
pub(crate) const MOST_GEOMETRIES: u32 = 1 << 16;

/// The host device's sizes (result, scratch, update scratch) of the inputs
/// at `inputs`, as it would build them; `Err` for what it would not build
/// from the description, `Ok(None)` without host ray tracing.
fn host_sizes(inputs: u64, seen: Option<&mut Stats>) -> Result<Option<[u64; 3]>, Refusal> {
    let h = header(inputs)?;
    let mut geometries = Vec::new();
    let mut read_ones = Vec::new();
    if !h.top {
        for i in 0..u64::from(h.count.min(MOST_GEOMETRIES)) {
            let g = geometry(h.descs + i * 56)?;
            read_ones.push(g);
        }
        for g in &read_ones {
            geometries.push(host_geometry(g, PRESENT)?);
        }
    }
    if let Some(s) = seen {
        s.geometries(&read_ones);
    }
    let Some(device) = device() else {
        return Ok(None);
    };
    let desc = D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS {
        Type: if h.top {
            D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_TOP_LEVEL
        } else {
            D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_BOTTOM_LEVEL
        },
        Flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAGS(h.flags as i32),
        NumDescs: if h.top {
            h.count
        } else {
            geometries.len() as u32
        },
        DescsLayout: D3D12_ELEMENTS_LAYOUT_ARRAY,
        Anonymous: if h.top {
            D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS_0 {
                InstanceDescs: if h.count > 0 { PRESENT } else { 0 },
            }
        } else {
            D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS_0 {
                pGeometryDescs: geometries.as_ptr(),
            }
        },
    };
    let mut info = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO::default();
    // SAFETY: inputs whose descriptions live through the call; the prebuild
    // reads no address, it only tells a null one from another.
    unsafe { device.GetRaytracingAccelerationStructurePrebuildInfo(&desc, &mut info) };
    Ok(Some([
        info.ResultDataMaxSizeInBytes,
        info.ScratchDataSizeInBytes,
        info.UpdateScratchDataSizeInBytes,
    ]))
}

/// What stands for an address in a prebuild: not null, never read.
pub(crate) const PRESENT: u64 = 0x1_0000;

/// The host device as `ID3D12Device5`, when it builds ray-tracing
/// structures (tier 1.0 or above; said once).
pub(crate) fn device() -> Option<ID3D12Device5> {
    static TIER: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let device = crate::host::host()?.device.cast::<ID3D12Device5>().ok()?;
    let ready = *TIER.get_or_init(|| {
        let mut o5 = D3D12_FEATURE_DATA_D3D12_OPTIONS5::default();
        // SAFETY: the feature's own structure and size.
        let ok = unsafe {
            device.CheckFeatureSupport(
                D3D12_FEATURE_D3D12_OPTIONS5,
                (&raw mut o5).cast(),
                size_of::<D3D12_FEATURE_DATA_D3D12_OPTIONS5>() as u32,
            )
        }
        .is_ok();
        let tier = o5.RaytracingTier.0;
        tracing::info!(
            ok,
            tier,
            "host ray tracing: the host device's ray-tracing tier (10: 1.0, 11: 1.1)"
        );
        ok && tier >= 10
    });
    ready.then_some(device)
}

/// One structure the title built or rehydrated, by its destination.
#[derive(Clone, Copy, Default)]
struct Standing {
    top: bool,
    rehydrated: bool,
    console: u64,
    host: u64,
}

#[derive(Default)]
struct Stats {
    prebuild_top: u64,
    prebuild_bottom: u64,
    prebuild_stream: u64,
    /// The prebuilds' result sizes summed: the DLL's, the host's (where it
    /// would build), the DLL's of those the host would not build.
    prebuilt_console: u64,
    prebuilt_host: u64,
    prebuilt_refused_console: u64,
    build_calls: u64,
    rehydrate_calls: u64,
    builds_top: u64,
    builds_bottom: u64,
    updates: u64,
    rehydrates: u64,
    instances: u64,
    /// Of every eighth top level built, its instances (at most
    /// [`LOOK_INSTANCES`]) as the title has written them by its call
    /// (`crate::host_rt` `instances`): top levels looked at, instances
    /// read, and by kind; top levels whose instances could not be read.
    tops_looked: u64,
    tops_unread: u64,
    looked: u64,
    looked_kinds: crate::host_rt::Kinds,
    copies: BTreeMap<u32, u64>,
    refused: BTreeMap<Refusal, u64>,
    geometries: u64,
    triangles: u64,
    transforms: u64,
    index_formats: BTreeMap<u32, u64>,
    vertex_formats: BTreeMap<u32, u64>,
    standing: HashMap<u64, Standing>,
    /// Title memory views the destinations lie in: (base -> (bytes, on
    /// the card)), of builds and copies, and of rehydrates.
    arena: BTreeMap<usize, (usize, bool)>,
    streamed: BTreeMap<usize, (usize, bool)>,
    outside: u64,
    /// The lowest and the highest end of the builds' destinations (with
    /// the DLL's sizes): how much of their view the structures span.
    arena_low: u64,
    arena_high: u64,
    /// The same of the bottom levels' destinations alone, and of the top
    /// levels'.
    bottom_low: u64,
    bottom_high: u64,
    top_low: u64,
    top_high: u64,
    walkers: BTreeSet<String>,
    walkers_said: usize,
}

impl Stats {
    fn geometries(&mut self, gs: &[Geometry]) {
        for g in gs {
            self.geometries += 1;
            self.triangles += triangles(g);
            self.transforms += u64::from(g.transform);
            *self.index_formats.entry(g.index_format).or_default() += 1;
            *self.vertex_formats.entry(g.vertex_format).or_default() += 1;
        }
    }

    fn refused(&mut self, r: Refusal) {
        *self.refused.entry(r).or_default() += 1;
    }

    fn lies_in(&mut self, dest: u64, rehydrated: bool) {
        match crate::um::view_at(dest as usize) {
            Some((base, len, card)) => {
                let set = if rehydrated {
                    &mut self.streamed
                } else {
                    &mut self.arena
                };
                if set.insert(base, (len, card)).is_none() && !rehydrated {
                    sample(base, len);
                }
            }
            None => self.outside += 1,
        }
    }
}

static STATS: Mutex<Option<Stats>> = Mutex::new(None);

fn with<R>(f: impl FnOnce(&mut Stats) -> R) -> R {
    let mut s = STATS.lock().unwrap_or_else(|e| e.into_inner());
    let r = f(s.get_or_insert_with(|| Stats {
        arena_low: u64::MAX,
        bottom_low: u64::MAX,
        top_low: u64::MAX,
        ..Default::default()
    }));
    drop(s);
    report();
    r
}

/// The title asked the DLL for the sizes of the inputs at `inputs`, and the
/// DLL answered `console` (result, scratch, update scratch).
pub fn prebuilt(inputs: u64, stream: u64, console: [u64; 3]) {
    if !on() {
        return;
    }
    let host = host_sizes(inputs, None);
    let top = header(inputs).is_ok_and(|h| h.top);
    with(|s| {
        if top {
            s.prebuild_top += 1;
        } else {
            s.prebuild_bottom += 1;
        }
        s.prebuild_stream += u64::from(stream != 0);
        match host {
            Ok(Some(h)) => {
                s.prebuilt_console += console[0];
                s.prebuilt_host += h[0];
            }
            Ok(None) => s.prebuilt_console += console[0],
            Err(r) => {
                s.refused(r);
                s.prebuilt_refused_console += console[0];
            }
        }
    });
}

/// One structure a build or rehydrate names: its destination, its inputs,
/// and what the DLL's prebuild says of them.
fn standing(
    s: &mut Stats,
    dest: u64,
    inputs: u64,
    rehydrated: bool,
    console: &dyn Fn(u64) -> [u64; 3],
) {
    let Ok(h) = header(inputs) else {
        s.refused(Refusal::Unreadable);
        return;
    };
    if h.top {
        s.builds_top += 1;
        s.instances += u64::from(h.count);
        if s.builds_top % 8 == 1 && h.count > 0 {
            look_at_instances(s, h);
        }
    } else if rehydrated {
        s.rehydrates += 1;
    } else {
        s.builds_bottom += 1;
    }
    if h.flags & 0x20 != 0 && !rehydrated {
        s.updates += 1;
        // An update of a structure that stands there: its sizes and
        // geometries are those of the build before (not read again).
        if s.standing.get(&dest).is_some_and(|x| x.top == h.top) {
            return;
        }
    }
    let host = match host_sizes(inputs, Some(s)) {
        Ok(h) => h.map_or(0, |h| h[0]),
        Err(r) => {
            s.refused(r);
            0
        }
    };
    let console = console(inputs)[0];
    s.standing.insert(
        dest,
        Standing {
            top: h.top,
            rehydrated,
            console,
            host,
        },
    );
    s.lies_in(dest, rehydrated);
    if !rehydrated {
        s.arena_low = s.arena_low.min(dest);
        s.arena_high = s.arena_high.max(dest + console);
        let (low, high) = if h.top {
            (&mut s.top_low, &mut s.top_high)
        } else {
            (&mut s.bottom_low, &mut s.bottom_high)
        };
        *low = (*low).min(dest);
        *high = (*high).max(dest + console);
    }
}

/// Instances read of one top level at most.
const LOOK_INSTANCES: u32 = 4096;

/// The instances of a top level about to be built, read as they are now,
/// by what they name: whether the title writes them before its call (the
/// host could then make its own from them there) or the card does later.
fn look_at_instances(s: &mut Stats, h: Header) {
    let n = h.count.min(LOOK_INSTANCES) as usize;
    let mut src = vec![0u8; n * crate::host_rt::INSTANCE];
    // SAFETY: a buffer of that many bytes; the title's instances, read with
    // faults caught.
    let read = h.descs != 0
        && unsafe { crate::safecopy::read_wc(src.as_mut_ptr(), h.descs as *const u8, src.len()) };
    if !read {
        s.tops_unread += 1;
        return;
    }
    let k = crate::host_rt::classify(&src, |at| s.standing.get(&at).is_some_and(|x| !x.top));
    s.tops_looked += 1;
    s.looked += n as u64;
    let l = &mut s.looked_kinds;
    l.known += k.known;
    l.unknown += k.unknown;
    l.none += k.none;
    l.zero += k.zero;
    l.high_flags += k.high_flags;
    l.masked += k.masked;
}

/// A build call: `count` descriptions of 80 bytes at `descs` (destination,
/// then the inputs); `console` is the DLL's prebuild of inputs.
pub fn built(count: u32, descs: u64, console: &dyn Fn(u64) -> [u64; 3]) {
    if !on() || descs == 0 {
        return;
    }
    with(|s| {
        s.build_calls += 1;
        for i in 0..u64::from(count.min(4096)) {
            let d = descs + i * 80;
            if let Some(dest) = read::<u64>(d).filter(|&a| a != 0) {
                standing(s, dest, d + 8, false, console);
            }
        }
    });
}

/// A rehydrate call: `count` descriptions of 48 bytes at `descs`
/// (destination, then the inputs).
pub fn rehydrated(count: u32, descs: u64, console: &dyn Fn(u64) -> [u64; 3]) {
    if !on() || descs == 0 {
        return;
    }
    with(|s| {
        s.rehydrate_calls += 1;
        for i in 0..u64::from(count.min(4096)) {
            let d = descs + i * 48;
            if let Some(dest) = read::<u64>(d).filter(|&a| a != 0) {
                standing(s, dest, d + 8, true, console);
            }
        }
    });
}

/// A copy of the structure at `source` to `dest` (`mode`: D3D12's, 0 clone,
/// 1 compact, ...).
pub fn copied(dest: u64, source: u64, mode: u32) {
    if !on() {
        return;
    }
    with(|s| {
        *s.copies.entry(mode).or_default() += 1;
        if let Some(from) = s.standing.get(&source).copied() {
            s.standing.insert(
                dest,
                Standing {
                    rehydrated: false,
                    ..from
                },
            );
        }
        s.lies_in(dest, false);
    });
}

/// The title pipelines whose program tests rays against structure nodes,
/// with its hash; and by hash what ran of them: dispatches, their groups,
/// indirect dispatches (groups unknown).
static WALKERS: Mutex<Option<HashMap<usize, String>>> = Mutex::new(None);
static RUNS: Mutex<BTreeMap<String, [u64; 3]>> = Mutex::new(BTreeMap::new());

/// A program of the title's pipeline `this` a list binds for the first
/// time: counted when it tests rays against structure nodes.
pub(crate) fn bound(this: usize, hash: &str, container: &[u8]) {
    if !on() || !walks(container) {
        return;
    }
    WALKERS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get_or_insert_with(Default::default)
        .insert(this, hash.to_owned());
    with(|s| {
        s.walkers.insert(hash.to_owned());
    });
}

/// A dispatch of the title's pipeline `this` recorded on the host:
/// counted when its program tests rays (`groups`: `None` for an indirect
/// one).
pub(crate) fn dispatched(this: usize, groups: Option<[u32; 3]>) {
    if !on() {
        return;
    }
    let Some(hash) = WALKERS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .and_then(|w| w.get(&this).cloned())
    else {
        return;
    };
    let mut runs = RUNS.lock().unwrap_or_else(|e| e.into_inner());
    let run = runs.entry(hash).or_default();
    match groups {
        Some([x, y, z]) => {
            run[0] += 1;
            run[1] += u64::from(x) * u64::from(y) * u64::from(z);
        }
        None => run[2] += 1,
    }
}

/// The bytes of a view looked at, one look a block.
const BLOCK: usize = 64 << 10;
const LOOK: usize = 256;

/// From the first build in it: every 10 s the first [`LOOK`] bytes of every
/// [`BLOCK`] of the view the builds' destinations lie in (`base`, `len`)
/// read (as the CPU sees the card's memory there), and how many blocks hold
/// a byte other than 0, inside the span the builds take and outside it,
/// and how many changed since the look before. With ray tracing off (the
/// builder's programs do not run) that says whether anything else writes
/// the title's structure memory.
fn sample(base: usize, len: usize) {
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| {
        let spawned = std::thread::Builder::new()
            .name("victory rt arena".into())
            .spawn(move || look_at(base, len));
        if let Err(e) = spawned {
            tracing::warn!(error = %e, "host ray tracing: no thread to look at the structure memory");
        }
    });
}

fn look_at(base: usize, len: usize) {
    let mut last = vec![0u64; len / BLOCK];
    let mut first = true;
    loop {
        std::thread::sleep(std::time::Duration::from_secs(10));
        // The span the builds take, and every structure built (not
        // rehydrated) since the start by where it lies: (start, end, top).
        let (low, high, bottom, top, mut built) = {
            let s = STATS.lock().unwrap_or_else(|e| e.into_inner());
            s.as_ref().map_or((0, 0, (0, 0), (0, 0), Vec::new()), |s| {
                let built: Vec<(u64, u64, bool)> = s
                    .standing
                    .iter()
                    .filter(|(_, x)| !x.rehydrated)
                    .map(|(&at, x)| (at, at + x.console.max(1), x.top))
                    .collect();
                (
                    s.arena_low,
                    s.arena_high,
                    (s.bottom_low, s.bottom_high),
                    (s.top_low, s.top_high),
                    built,
                )
            })
        };
        built.sort_unstable();
        // The structure that lies over [at, at + LOOK), if one does.
        let over = |at: u64| -> Option<bool> {
            let i = built.partition_point(|&(start, _, _)| start < at + LOOK as u64);
            built[..i]
                .iter()
                .rev()
                .take(64)
                .find(|&&(_, end, _)| end > at)
                .map(|&(_, _, top)| top)
        };
        let started = crate::host::now_ms();
        let mut buf = [0u8; LOOK];
        // Not all 0: on a bottom level's destination, a top level's, other
        // in the span, outside it; changed: on a destination, other in the
        // span, outside it.
        let [mut on_bottom, mut on_top, mut other, mut outside] = [0u64; 4];
        let [mut changed_on, mut changed_other, mut changed_outside] = [0u64; 3];
        let [mut failed, mut span] = [0u64; 2];
        // Of the blocks in the bottom levels' span alone: on no structure,
        // not all 0, and changed.
        let [mut bottom_blocks, mut bottom_other, mut bottom_changed] = [0u64; 3];
        let mut examples = Vec::new();
        for (i, seen) in last.iter_mut().enumerate() {
            let at = base + i * BLOCK;
            let in_span = (at as u64) < high && (at + BLOCK) as u64 > low;
            span += u64::from(in_span);
            // SAFETY: a view of title memory, read through the copy that
            // fails instead of faulting where it is not mapped.
            if !unsafe { crate::safecopy::read_wc(buf.as_mut_ptr(), at as *const u8, LOOK) } {
                failed += 1;
                continue;
            }
            let sum = buf.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, &b| {
                (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3)
            });
            let structure = if in_span { over(at as u64) } else { None };
            let in_bottom = (at as u64) < bottom.1 && (at + BLOCK) as u64 > bottom.0;
            bottom_blocks += u64::from(in_bottom);
            if in_bottom && structure.is_none() {
                bottom_other += u64::from(buf.iter().any(|&b| b != 0));
                bottom_changed += u64::from(!first && sum != *seen);
            }
            if buf.iter().any(|&b| b != 0) {
                match (in_span, structure) {
                    (true, Some(false)) => on_bottom += 1,
                    (true, Some(true)) => on_top += 1,
                    (true, None) => {
                        other += 1;
                        if examples.len() < 8 {
                            examples.push(format!("+{}k", (i * BLOCK) >> 10));
                        }
                    }
                    (false, _) => outside += 1,
                }
            }
            if !first && sum != *seen {
                match (in_span, structure.is_some()) {
                    (true, true) => changed_on += 1,
                    (true, false) => changed_other += 1,
                    (false, _) => changed_outside += 1,
                }
            }
            *seen = sum;
        }
        first = false;
        let offset = |a: u64| a.saturating_sub(base as u64) >> 20;
        tracing::info!(
            view_mb = len >> 20,
            blocks = last.len(),
            span_from_mb = offset(low),
            span_to_mb = offset(high),
            span_blocks = span,
            bottom_from_mb = offset(bottom.0),
            bottom_to_mb = offset(bottom.1),
            top_from_mb = offset(top.0),
            top_to_mb = offset(top.1),
            bottom_blocks,
            written_other_in_bottom = bottom_other,
            changed_other_in_bottom = bottom_changed,
            structures = built.len(),
            written_on_bottom = on_bottom,
            written_on_top = on_top,
            written_other_in_span = other,
            written_outside = outside,
            changed_on_structures = changed_on,
            changed_other_in_span = changed_other,
            changed_outside,
            other_in_span = %examples.join(" "),
            unread = failed,
            ms = crate::host::now_ms() - started,
            "host ray tracing: the structure memory's view, blocks of 64 KiB whose first 256 bytes are not all 0 (on a structure built since the start, other in the span the builds take, outside it), changed since 10 s before"
        );
    }
}

/// Whether the program in `container` holds a ray-structure node test.
fn walks(container: &[u8]) -> bool {
    let Ok(c) = victory_shader::Container::parse(container) else {
        return false;
    };
    let Some(part) = c
        .part(victory_shader::FourCC::DXIL)
        .or(c.part(victory_shader::FourCC::ACCC))
    else {
        return false;
    };
    victory_shader::native_programs(part.data).is_ok_and(|programs| {
        programs.iter().any(|p| {
            victory_shader::gfx10::decode(&p.code).is_ok_and(|code| {
                code.iter()
                    .any(|i| i.name().is_some_and(|n| n.starts_with("image_bvh")))
            })
        })
    })
}

fn mb(b: u64) -> u64 {
    b >> 20
}

fn formats(m: &BTreeMap<u32, u64>) -> String {
    m.iter()
        .map(|(f, n)| format!("{f}:{n}"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Every 10 s, the counts since the start.
fn report() {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let now = crate::host::now_ms();
    let next = NEXT.load(Relaxed);
    if now < next
        || NEXT
            .compare_exchange(next, now + 10_000, Relaxed, Relaxed)
            .is_err()
    {
        return;
    }
    let mut guard = STATS.lock().unwrap_or_else(|e| e.into_inner());
    let Some(s) = guard.as_mut() else {
        return;
    };
    tracing::info!(
        prebuild_top = s.prebuild_top,
        prebuild_bottom = s.prebuild_bottom,
        prebuild_stream = s.prebuild_stream,
        build_calls = s.build_calls,
        builds_top = s.builds_top,
        builds_bottom = s.builds_bottom,
        updates = s.updates,
        instances = s.instances,
        tops_looked = s.tops_looked,
        tops_unread = s.tops_unread,
        instances_looked = s.looked,
        instances_on_bottoms = s.looked_kinds.known,
        instances_on_no_bottom = s.looked_kinds.unknown,
        instances_without_structure = s.looked_kinds.none,
        instances_all_zero = s.looked_kinds.zero,
        instances_high_flags = s.looked_kinds.high_flags,
        instances_mask_0 = s.looked_kinds.masked,
        rehydrate_calls = s.rehydrate_calls,
        rehydrates = s.rehydrates,
        copies_by_mode = %formats(&s.copies),
        "host ray tracing: the builder's calls since the start (VICTORY_HOST_RT=report)"
    );
    let refused = s
        .refused
        .iter()
        .map(|(r, n)| format!("{r:?}:{n}"))
        .collect::<Vec<_>>()
        .join(" ");
    tracing::info!(
        geometries = s.geometries,
        triangles = s.triangles,
        with_transform = s.transforms,
        index_formats = %formats(&s.index_formats),
        vertex_formats = %formats(&s.vertex_formats),
        refused = %refused,
        "host ray tracing: the geometries of the bottom levels built and rehydrated since the start (formats as format:count)"
    );
    let sum = |f: &dyn Fn(&Standing) -> bool, host: bool| -> u64 {
        s.standing
            .values()
            .filter(|x| f(x))
            .map(|x| if host { x.host } else { x.console })
            .sum()
    };
    let tops = |x: &Standing| x.top;
    let built = |x: &Standing| !x.top && !x.rehydrated;
    let rehydrated = |x: &Standing| x.rehydrated;
    let views = |m: &BTreeMap<usize, (usize, bool)>| {
        let all: usize = m.values().map(|v| v.0).sum();
        let card: usize = m.values().filter(|v| v.1).map(|v| v.0).sum();
        (m.len(), mb(all as u64), mb(card as u64))
    };
    let (arena_views, arena_mb, arena_card_mb) = views(&s.arena);
    let (streamed_views, streamed_mb, streamed_card_mb) = views(&s.streamed);
    tracing::info!(
        structures = s.standing.len(),
        top_console_mb = mb(sum(&tops, false)),
        top_host_mb = mb(sum(&tops, true)),
        built_console_mb = mb(sum(&built, false)),
        built_host_mb = mb(sum(&built, true)),
        rehydrated_console_mb = mb(sum(&rehydrated, false)),
        rehydrated_host_mb = mb(sum(&rehydrated, true)),
        prebuilt_console_mb = mb(s.prebuilt_console),
        prebuilt_host_mb = mb(s.prebuilt_host),
        prebuilt_refused_console_mb = mb(s.prebuilt_refused_console),
        arena_views,
        arena_mb,
        arena_card_mb,
        streamed_views,
        streamed_mb,
        streamed_card_mb,
        outside_views = s.outside,
        arena_span_mb = mb(s.arena_high.saturating_sub(s.arena_low)),
        "host ray tracing: sizes, the DLL's against the host's (structures standing by destination; prebuilds summed over every call) and the title memory views the structures lie in"
    );
    let runs = RUNS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .map(|(h, [n, g, i])| format!("{h}:{n}/{g}/{i}"))
        .collect::<Vec<_>>()
        .join(" ");
    if !runs.is_empty() {
        tracing::info!(
            frame = crate::frame::current(),
            %runs,
            "host ray tracing: programs that test rays, dispatched since the start (hash:dispatches/groups/indirect)"
        );
    }
    if s.walkers.len() != s.walkers_said {
        s.walkers_said = s.walkers.len();
        let hashes = s.walkers.iter().cloned().collect::<Vec<_>>().join(" ");
        tracing::info!(n = s.walkers.len(), %hashes, "host ray tracing: programs bound that test rays against structure nodes");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mode_is_off_unless_report_or_1() {
        assert_eq!(parse(None), Mode::Off);
        assert_eq!(parse(Some("0")), Mode::Off);
        assert_eq!(parse(Some(" report ")), Mode::Report);
        assert_eq!(parse(Some("1")), Mode::Build);
        assert_eq!(parse(Some("yes")), Mode::Off);
    }

    #[test]
    fn inputs_and_geometries_read_as_the_title_writes_them() {
        let mut inputs = [0u8; 24];
        inputs[0..4].copy_from_slice(&1u32.to_le_bytes());
        inputs[4..8].copy_from_slice(&0x1C2u32.to_le_bytes());
        inputs[8..12].copy_from_slice(&2u32.to_le_bytes());
        let mut g = [0u8; 56];
        g[4..8].copy_from_slice(&1u32.to_le_bytes());
        g[8..16].copy_from_slice(&0x1234u64.to_le_bytes());
        g[16..20].copy_from_slice(&53u32.to_le_bytes());
        g[20..24].copy_from_slice(&16u32.to_le_bytes());
        g[24..28].copy_from_slice(&301u32.to_le_bytes());
        g[28..32].copy_from_slice(&90u32.to_le_bytes());
        g[48..56].copy_from_slice(&(0x8000u64 | 8).to_le_bytes());
        inputs[16..24].copy_from_slice(&(g.as_ptr() as u64).to_le_bytes());
        let h = header(inputs.as_ptr() as u64).unwrap();
        assert_eq!(
            h,
            Header {
                top: false,
                flags: 2,
                count: 2,
                descs: g.as_ptr() as u64
            }
        );
        let geometry = geometry(g.as_ptr() as u64).unwrap();
        assert_eq!(
            geometry,
            Geometry {
                flags: 1,
                transform: true,
                index_format: 53,
                vertex_format: 16,
                indices: 301,
                vertices: 90,
                stride: 8,
                swap: true
            }
        );
        assert_eq!(triangles(&geometry), 100);
        let host = host_geometry(&geometry, PRESENT).unwrap();
        // SAFETY: a triangles description, made above.
        let t = unsafe { host.Anonymous.Triangles };
        assert_eq!((t.IndexFormat, t.IndexCount), (DXGI_FORMAT_R16_UINT, 300));
        assert_eq!(
            (t.VertexFormat, t.VertexBuffer.StrideInBytes),
            (DXGI_FORMAT_R32G32B32_FLOAT, 12)
        );
        assert_eq!(t.Transform3x4, PRESENT);
    }

    #[test]
    fn what_the_host_would_not_build_is_said_why() {
        let mut g = [0u8; 56];
        g[0..4].copy_from_slice(&1u32.to_le_bytes());
        assert_eq!(geometry(g.as_ptr() as u64), Err(Refusal::Procedural));
        let odd = Geometry {
            flags: 0,
            transform: false,
            index_format: 0,
            vertex_format: 6,
            indices: 0,
            vertices: 3,
            stride: 10,
            swap: false,
        };
        assert_eq!(host_geometry(&odd, PRESENT).err(), Some(Refusal::Alignment));
        let unknown = Geometry {
            index_format: 99,
            stride: 12,
            ..odd
        };
        assert_eq!(
            host_geometry(&unknown, PRESENT).err(),
            Some(Refusal::IndexFormat)
        );
        let mut layout = [0u8; 24];
        layout[8..12].copy_from_slice(&1u32.to_le_bytes());
        layout[12..16].copy_from_slice(&1u32.to_le_bytes());
        assert_eq!(header(layout.as_ptr() as u64), Err(Refusal::Layout));
    }
}
