//! Host ray-tracing structures, step 1 (`VICTORY_HOST_RT=1`, off by
//! default): the bottom levels the title builds whole or rehydrates are
//! built a second time by the host device, from the same geometries, into
//! memory of its own, and so are its top levels. The call still goes to the
//! DLL as before, and nothing reads the host's structures yet: no ray finds
//! them (the later steps of the plan). What this step shows is what building them costs:
//! time on the card, memory on it, and whether the driver takes it.
//!
//! **What is built.** A bottom level of triangle geometries. Their buffers
//! are read where they lie in title memory the card sees
//! ([`crate::um::gpu_at`]). Two console formats are decoded on the CPU
//! first ([`decode`]) and uploaded: packed 16-bit indices (format 53) and
//! quantised positions (format 16). The bytes are read at the title's call,
//! as the title memory holds them then. A decoded index past the vertex
//! count, or a position that is not finite, leaves the structure out
//! (counted). Updates of bottom levels are counted and left to the DLL
//! alone: the host's structure stays as it was last built.
//!
//! **Top levels** (`VICTORY_HOST_RT_TOPS=0`: not built). The title has
//! written a top level's instances by its call, naming its bottom levels.
//! They are read there and made the host's ([`instances::translate`]):
//! each names the host's bottom level that stands at that address now, and
//! one the host has none for gets mask 0. The top levels are built after
//! the call's bottom levels, behind a barrier, one host top level per title
//! destination; an update is built whole. A bottom level built in another
//! list that the card runs later is not there yet when the top level is
//! built, which would only matter to rays.
//!
//! The builds are recorded on the host list behind the title's list, at the
//! title's call, between two barriers ([`crate::external::record`]).
//!
//! **Memory.** Destinations, scratch and uploads are ranges of a few large
//! buffers (64 MB each, or one the size of a larger need): few
//! allocations, which spares the driver's table of mappings. Destinations
//! take at most [`DEST_MOST`] on the card, scratch at most [`SCRATCH_MOST`],
//! and uploads at most [`UPLOAD_MOST`] of the PC's memory; past that a
//! build is left out (counted). A structure built over at the same address,
//! and every scratch and upload range, is given back once the submissions
//! that may use it have finished ([`crate::host::retire`]).
//!
//! **Out of the game.** `VICTORY_HOST_RT_CAPTURE=<dir>` (with `report` or
//! `1`) writes the first bottom levels the host would build to `<dir>`, with
//! their buffers' bytes as the title has them (packed and quantised ones
//! undecoded). The ignored test `probe_builds_captured_bottom_levels` builds
//! them on the PC's GPU with this module's own code
//! (`VICTORY_HOST_RT_PROBE=<dir>`).

mod decode;
mod instances;

pub(crate) use instances::{INSTANCE, Kinds, classify};

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Mutex, MutexGuard};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;
use windows::core::Interface;

use crate::rt_report::{
    Geometry, MOST_GEOMETRIES, PRESENT, Refusal, buffers, component, geometry, header,
    host_geometry, read,
};

/// D3D12's flag of an update.
const UPDATE: u32 = 0x20;

/// Why a bottom level is not built by the host.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Skip {
    Top,
    Update,
    Refused(Refusal),
    NotSeenByCard,
    Unaligned,
    Empty,
    /// A packed or quantised buffer not read or not decoded whole.
    Undecodable,
    /// Decoded, an index past the vertex count or a position not finite.
    Invalid,
}

/// One of a geometry's buffers (transform, index, vertex): none, on the
/// card at a host address, or the title's bytes, which the host uploads (a
/// packed or quantised buffer's decoded first).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Buffer {
    None,
    Card(u64),
    Bytes(Vec<u8>),
}

fn packed_slot(g: &Geometry, slot: usize) -> bool {
    (slot == 1 && g.index_format == 53) || (slot == 2 && g.vertex_format == 16)
}

/// The bytes of one vertex of `format` that the host reads.
fn element(format: u32) -> Option<u64> {
    match format {
        6 => Some(12),
        16 | 10 | 11 | 13 => Some(8),
        24 | 28 | 31 | 34 | 35 | 37 => Some(4),
        49 | 51 => Some(2),
        _ => None,
    }
}

/// The bytes the host reads of a geometry's transform, index buffer and
/// vertex buffer. A packed index buffer's (format 53) is a stand-in: its
/// bytes come from its header ([`decode::packed_len`]). A quantised vertex
/// buffer's header lies before it ([`decode::HEADER`]).
pub(crate) fn lengths(g: &Geometry) -> Option<[u64; 3]> {
    let index = match g.index_format {
        0 => 0,
        57 | 53 => 2 * u64::from(g.indices),
        42 => 4 * u64::from(g.indices),
        _ => return None,
    };
    let vertex = match g.vertices {
        0 => 0,
        n => u64::from(n - 1) * g.stride + element(g.vertex_format)?,
    };
    Some([if g.transform { 48 } else { 0 }, index, vertex])
}

/// One geometry ready for the host: its description, with 0 for the
/// addresses of buffers still to upload, and those buffers' bytes by slot
/// (transform, index, vertex).
pub(crate) struct Ready {
    pub(crate) desc: D3D12_RAYTRACING_GEOMETRY_DESC,
    pub(crate) uploads: [Option<Vec<u8>>; 3],
    pub(crate) decoded: bool,
}

/// The host's description of geometry `g` with its buffers `raw`; a packed
/// index buffer and quantised positions decoded.
pub(crate) fn prepare(g: &Geometry, raw: [Buffer; 3]) -> Result<Ready, Skip> {
    let mut d = host_geometry(g, PRESENT).map_err(Skip::Refused)?;
    let [transform, index, vertex] = raw;
    let mut decoded = false;
    let index = match (g.index_format, index) {
        (53, Buffer::Bytes(b)) => {
            let indices = decode::unpack(&b, g.indices / 3, g.swap).ok_or(Skip::Undecodable)?;
            if indices.iter().any(|&i| u32::from(i) >= g.vertices) {
                return Err(Skip::Invalid);
            }
            decoded = true;
            Buffer::Bytes(indices.iter().flat_map(|i| i.to_le_bytes()).collect())
        }
        (53, _) => return Err(Skip::Undecodable),
        (_, other) => other,
    };
    let vertex = match (g.vertex_format, vertex) {
        (16, Buffer::Bytes(b)) => {
            let p = decode::unquantise(&b, g.vertices, g.stride).ok_or(Skip::Undecodable)?;
            if !p.iter().all(|x| x.is_finite()) {
                return Err(Skip::Invalid);
            }
            decoded = true;
            Buffer::Bytes(p.iter().flat_map(|x| x.to_le_bytes()).collect())
        }
        (16, _) => return Err(Skip::Undecodable),
        (_, other) => other,
    };
    let index_size = if matches!(g.index_format, 57 | 53) {
        2
    } else {
        4
    };
    let comp = component(g.vertex_format).unwrap_or(1);
    let mut at = [0u64; 3];
    let mut uploads: [Option<Vec<u8>>; 3] = Default::default();
    for (k, b) in [transform, index, vertex].into_iter().enumerate() {
        match b {
            Buffer::None => {}
            Buffer::Card(a) => at[k] = a,
            Buffer::Bytes(bytes) => uploads[k] = Some(bytes),
        }
    }
    if at[0] % 16 != 0 || at[1] % index_size != 0 || at[2] % comp != 0 {
        return Err(Skip::Unaligned);
    }
    set_addresses(&mut d, at);
    Ok(Ready {
        desc: d,
        uploads,
        decoded,
    })
}

fn set_addresses(d: &mut D3D12_RAYTRACING_GEOMETRY_DESC, at: [u64; 3]) {
    // SAFETY: the descriptions made here are of triangles.
    let mut t = unsafe { d.Anonymous.Triangles };
    t.Transform3x4 = at[0];
    t.IndexBuffer = at[1];
    t.VertexBuffer.StartAddress = at[2];
    d.Anonymous = D3D12_RAYTRACING_GEOMETRY_DESC_0 { Triangles: t };
}

/// One bottom level to build: its flags (without an update's), its
/// geometries as the host builds them, and the bytes to upload for them
/// (geometry, slot, bytes).
pub(crate) struct Job {
    pub(crate) flags: u32,
    pub(crate) descs: Vec<D3D12_RAYTRACING_GEOMETRY_DESC>,
    pub(crate) uploads: Vec<(usize, usize, Vec<u8>)>,
    pub(crate) triangles: u64,
    pub(crate) decoded: u64,
}

impl Job {
    pub(crate) fn new(flags: u32) -> Self {
        Self {
            flags,
            descs: Vec::new(),
            uploads: Vec::new(),
            triangles: 0,
            decoded: 0,
        }
    }

    pub(crate) fn add(&mut self, g: &Geometry, ready: Ready) {
        let i = self.descs.len();
        self.descs.push(ready.desc);
        for (slot, bytes) in ready.uploads.into_iter().enumerate() {
            if let Some(bytes) = bytes {
                self.uploads.push((i, slot, bytes));
            }
        }
        self.triangles += triangles_of(g);
        self.decoded += u64::from(ready.decoded);
    }

    /// Bytes to upload, on [`ALIGN`] each.
    fn upload_bytes(&self) -> u64 {
        self.uploads
            .iter()
            .map(|(_, _, b)| (b.len() as u64).max(1).next_multiple_of(ALIGN))
            .sum()
    }

    /// Writes the uploads into one range of `arena` and puts their
    /// addresses in the descriptions; the range, if there were uploads.
    pub(crate) fn upload(
        &mut self,
        device: &ID3D12Device,
        arena: &mut Arena,
    ) -> Result<Option<Range>, ()> {
        let total = self.upload_bytes();
        if total == 0 {
            return Ok(None);
        }
        let (range, gpu) = arena.take(device, total).ok_or(())?;
        let mut offset = 0;
        for (i, slot, bytes) in &self.uploads {
            arena.write(range, offset, bytes);
            // SAFETY: the descriptions made here are of triangles.
            let t = unsafe { self.descs[*i].Anonymous.Triangles };
            let mut at = [t.Transform3x4, t.IndexBuffer, t.VertexBuffer.StartAddress];
            at[*slot] = gpu + offset;
            set_addresses(&mut self.descs[*i], at);
            offset += (bytes.len() as u64).max(1).next_multiple_of(ALIGN);
        }
        Ok(Some(range))
    }
}

pub(crate) fn inputs(job: &Job) -> D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS {
    D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS {
        Type: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_BOTTOM_LEVEL,
        Flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAGS(job.flags as i32),
        NumDescs: job.descs.len() as u32,
        DescsLayout: D3D12_ELEMENTS_LAYOUT_ARRAY,
        Anonymous: D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS_0 {
            pGeometryDescs: job.descs.as_ptr(),
        },
    }
}

/// The host's sizes of a job's structure and of its scratch.
pub(crate) fn sizes(device: &ID3D12Device5, job: &Job) -> [u64; 2] {
    let mut info = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO::default();
    let inputs = inputs(job);
    // SAFETY: inputs whose descriptions live through the call.
    unsafe { device.GetRaytracingAccelerationStructurePrebuildInfo(&inputs, &mut info) };
    [info.ResultDataMaxSizeInBytes, info.ScratchDataSizeInBytes]
}

/// Records the build of `job` at `dest` with `scratch` (host addresses).
pub(crate) fn record_one(list: &ID3D12GraphicsCommandList4, job: &Job, dest: u64, scratch: u64) {
    let desc = D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC {
        DestAccelerationStructureData: dest,
        Inputs: inputs(job),
        SourceAccelerationStructureData: 0,
        ScratchAccelerationStructureData: scratch,
    };
    // SAFETY: an open list; the descriptions live through the call, the
    // destination, scratch and uploads are ranges of buffers that outlive
    // the list's submission.
    unsafe { list.BuildRaytracingAccelerationStructure(&desc, None) };
}

/// A top level of `count` instances at host address `instances` (64
/// bytes each, [`instances::translate`]d).
pub(crate) fn top_inputs(
    flags: u32,
    count: u32,
    instances: u64,
) -> D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS {
    D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS {
        Type: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_TOP_LEVEL,
        Flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAGS((flags & !UPDATE) as i32),
        NumDescs: count,
        DescsLayout: D3D12_ELEMENTS_LAYOUT_ARRAY,
        Anonymous: D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS_0 {
            InstanceDescs: instances,
        },
    }
}

/// The host's sizes of a top level of `count` instances and of its scratch.
pub(crate) fn top_sizes(device: &ID3D12Device5, flags: u32, count: u32) -> [u64; 2] {
    let mut info = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO::default();
    let inputs = top_inputs(flags, count, if count > 0 { PRESENT } else { 0 });
    // SAFETY: the prebuild reads no address.
    unsafe { device.GetRaytracingAccelerationStructurePrebuildInfo(&inputs, &mut info) };
    [info.ResultDataMaxSizeInBytes, info.ScratchDataSizeInBytes]
}

/// Records the build of a top level (host addresses).
pub(crate) fn record_top(
    list: &ID3D12GraphicsCommandList4,
    flags: u32,
    count: u32,
    instances: u64,
    dest: u64,
    scratch: u64,
) {
    let desc = D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC {
        DestAccelerationStructureData: dest,
        Inputs: top_inputs(flags, count, instances),
        SourceAccelerationStructureData: 0,
        ScratchAccelerationStructureData: scratch,
    };
    // SAFETY: an open list; the instances, destination and scratch are
    // ranges of buffers that outlive the list's submission, and the bottom
    // levels the instances name were built before a barrier.
    unsafe { list.BuildRaytracingAccelerationStructure(&desc, None) };
}

pub(crate) fn uav_barrier(list: &ID3D12GraphicsCommandList4) {
    let barrier = D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
        ..Default::default()
    };
    // SAFETY: an open list; the barrier names no resource.
    unsafe { list.ResourceBarrier(&[barrier]) };
}

/// `len` bytes of title memory at `at`, read with faults caught.
fn read_title(at: u64, len: u64) -> Option<Vec<u8>> {
    if at == 0 || len > CAPTURE_ONE {
        return None;
    }
    let mut out = vec![0u8; len as usize];
    // SAFETY: a buffer of `len` bytes; the title address is read with
    // faults caught.
    unsafe { crate::safecopy::read_wc(out.as_mut_ptr(), at as *const u8, out.len()) }.then_some(out)
}

/// The title's bytes of a packed index buffer at `at` (from its header to
/// its end), or of quantised positions of `len` bytes at `at` (with their
/// header before them).
fn packed_bytes(slot: usize, at: u64, len: u64) -> Option<Vec<u8>> {
    if slot == 2 {
        let header = at.checked_sub(decode::HEADER)?;
        return read_title(header, decode::HEADER + len);
    }
    let head = read_title(at, 12)?;
    let word = |i: usize| u32::from_le_bytes(head[4 * i..4 * i + 4].try_into().unwrap());
    let head = [word(0), word(1), word(2)];
    let blocks = u64::from(head[0] & 0x1_FFFF);
    let records = if blocks <= 4096 {
        read_title(at + 12, 16 * blocks)?
    } else {
        Vec::new()
    };
    read_title(at, decode::packed_len(head, &records)?)
}

/// A title geometry at `g` and its buffers: packed and quantised ones as
/// the title's bytes, the others where the card sees them (`as_bytes`: as
/// the title's bytes too, for a capture).
fn take_geometry(g: u64, as_bytes: bool) -> Result<(Geometry, [Buffer; 3]), Skip> {
    let geometry = geometry(g).map_err(Skip::Refused)?;
    host_geometry(&geometry, PRESENT).map_err(Skip::Refused)?;
    let titles = buffers(g).ok_or(Skip::Refused(Refusal::Unreadable))?;
    let lens = lengths(&geometry).ok_or(Skip::Refused(Refusal::VertexFormat))?;
    let mut out = [Buffer::None, Buffer::None, Buffer::None];
    for k in 0..3 {
        if lens[k] == 0 {
            continue;
        }
        if titles[k] == 0 {
            return Err(Skip::Refused(Refusal::Unreadable));
        }
        out[k] = if packed_slot(&geometry, k) {
            Buffer::Bytes(packed_bytes(k, titles[k], lens[k]).ok_or(Skip::Undecodable)?)
        } else if as_bytes {
            Buffer::Bytes(read_title(titles[k], lens[k]).ok_or(Skip::Refused(Refusal::Unreadable))?)
        } else {
            Buffer::Card(crate::um::gpu_at(titles[k], lens[k]).ok_or(Skip::NotSeenByCard)?)
        };
    }
    Ok((geometry, out))
}

/// The bottom level of the inputs at `inputs`, as the host builds it.
fn plan(inputs: u64) -> Result<Job, Skip> {
    let h = header(inputs).map_err(Skip::Refused)?;
    if h.top {
        return Err(Skip::Top);
    }
    if h.flags & UPDATE != 0 {
        return Err(Skip::Update);
    }
    if h.count == 0 || h.count > MOST_GEOMETRIES {
        return Err(Skip::Empty);
    }
    let mut job = Job::new(h.flags);
    for i in 0..u64::from(h.count) {
        let (g, raw) = take_geometry(h.descs + i * 56, false)?;
        let ready = prepare(&g, raw)?;
        job.add(&g, ready);
    }
    Ok(job)
}

fn triangles_of(g: &Geometry) -> u64 {
    u64::from(if g.index_format == 0 {
        g.vertices
    } else {
        g.indices
    }) / 3
}

/// The size of one buffer of an arena, unless a need is larger.
const CHUNK: u64 = 64 << 20;
/// D3D12's alignment of a structure and of its scratch.
const ALIGN: u64 = 256;
/// The most the destinations' and the scratch's buffers take on the card,
/// and the uploads' in the PC's memory.
const DEST_MOST: u64 = 1536 << 20;
const SCRATCH_MOST: u64 = 512 << 20;
const UPLOAD_MOST: u64 = 256 << 20;

/// The free ranges of one buffer: first fit, joined again when given back.
pub(crate) struct Spaces {
    len: u64,
    free: BTreeMap<u64, u64>,
}

impl Spaces {
    pub(crate) fn new(len: u64) -> Self {
        Self {
            len,
            free: BTreeMap::from([(0, len)]),
        }
    }

    pub(crate) fn take(&mut self, len: u64) -> Option<u64> {
        let (&at, &free) = self.free.iter().find(|&(_, &free)| free >= len)?;
        self.free.remove(&at);
        if free > len {
            self.free.insert(at + len, free - len);
        }
        Some(at)
    }

    pub(crate) fn give(&mut self, at: u64, len: u64) {
        let (mut start, mut end) = (at, at + len);
        if let Some((&before, &l)) = self.free.range(..at).next_back()
            && before + l == at
        {
            self.free.remove(&before);
            start = before;
        }
        if let Some(l) = self.free.remove(&end) {
            end += l;
        }
        self.free.insert(start, end - start);
    }

    pub(crate) fn free(&self) -> u64 {
        self.free.values().sum()
    }
}

/// A range of one of an arena's buffers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Range {
    chunk: u32,
    at: u64,
    len: u64,
}

struct Chunk {
    /// Held, not read: the chunk's ranges live as long as it.
    #[allow(dead_code)]
    buffer: ID3D12Resource,
    gpu: u64,
    /// Where the CPU writes it (an upload buffer's), else 0.
    cpu: usize,
    spaces: Spaces,
}

/// Buffers of the host's own, on the card (in one state) or for uploads,
/// handed out in ranges.
pub(crate) struct Arena {
    upload: bool,
    state: D3D12_RESOURCE_STATES,
    most: u64,
    chunks: Vec<Chunk>,
}

impl Arena {
    /// Buffers on the card, which shaders may write, in `state`.
    pub(crate) fn new(state: D3D12_RESOURCE_STATES, most: u64) -> Self {
        Self {
            upload: false,
            state,
            most,
            chunks: Vec::new(),
        }
    }

    /// Upload buffers, which the CPU writes and the card reads.
    pub(crate) fn uploads(most: u64) -> Self {
        Self {
            upload: true,
            state: D3D12_RESOURCE_STATE_GENERIC_READ,
            most,
            chunks: Vec::new(),
        }
    }

    /// A range of `len` bytes and its host address; a new buffer when none
    /// has room, while the arena stays within its most.
    pub(crate) fn take(&mut self, device: &ID3D12Device, len: u64) -> Option<(Range, u64)> {
        let len = len.max(1).next_multiple_of(ALIGN);
        for (i, c) in self.chunks.iter_mut().enumerate() {
            if let Some(at) = c.spaces.take(len) {
                return Some((
                    Range {
                        chunk: i as u32,
                        at,
                        len,
                    },
                    c.gpu + at,
                ));
            }
        }
        let size = len.max(CHUNK);
        if self.bytes() + size > self.most {
            return None;
        }
        let buffer = buffer(device, size, self.upload, self.state)?;
        // SAFETY: a buffer just made.
        let gpu = unsafe { buffer.GetGPUVirtualAddress() };
        let mut cpu = std::ptr::null_mut();
        if self.upload {
            let nothing_read = D3D12_RANGE { Begin: 0, End: 0 };
            // SAFETY: an upload buffer just made, mapped for its lifetime.
            unsafe { buffer.Map(0, Some(&nothing_read), Some(&mut cpu)) }.ok()?;
        }
        let mut spaces = Spaces::new(size);
        let at = spaces.take(len)?;
        self.chunks.push(Chunk {
            buffer,
            gpu,
            cpu: cpu as usize,
            spaces,
        });
        Some((
            Range {
                chunk: self.chunks.len() as u32 - 1,
                at,
                len,
            },
            gpu + at,
        ))
    }

    /// Writes `bytes` at `offset` into range `r` of an upload arena.
    pub(crate) fn write(&self, r: Range, offset: u64, bytes: &[u8]) {
        let Some(c) = self.chunks.get(r.chunk as usize) else {
            return;
        };
        if c.cpu == 0 || offset + bytes.len() as u64 > r.len {
            return;
        }
        // SAFETY: within a range handed out of a mapped upload buffer,
        // which no other range overlaps.
        unsafe {
            std::ptr::copy_nonoverlapping(
                bytes.as_ptr(),
                (c.cpu as *mut u8).add((r.at + offset) as usize),
                bytes.len(),
            );
        }
    }

    /// The host address of range `r`.
    pub(crate) fn gpu(&self, r: Range) -> u64 {
        self.chunks
            .get(r.chunk as usize)
            .map_or(0, |c| c.gpu + r.at)
    }

    pub(crate) fn give(&mut self, r: Range) {
        if let Some(c) = self.chunks.get_mut(r.chunk as usize) {
            c.spaces.give(r.at, r.len);
        }
    }

    /// The bytes of its buffers, and of those the bytes handed out.
    pub(crate) fn bytes(&self) -> u64 {
        self.chunks.iter().map(|c| c.spaces.len).sum()
    }

    pub(crate) fn used(&self) -> u64 {
        self.chunks
            .iter()
            .map(|c| c.spaces.len - c.spaces.free())
            .sum()
    }

    #[cfg(test)]
    fn buffer(&self, r: Range) -> Option<&ID3D12Resource> {
        self.chunks.get(r.chunk as usize).map(|c| &c.buffer)
    }
}

/// A buffer of `size` bytes: on the card, which shaders may write, or an
/// upload buffer; in `state`.
fn buffer(
    device: &ID3D12Device,
    size: u64,
    upload: bool,
    state: D3D12_RESOURCE_STATES,
) -> Option<ID3D12Resource> {
    let heap = D3D12_HEAP_PROPERTIES {
        Type: if upload {
            D3D12_HEAP_TYPE_UPLOAD
        } else {
            D3D12_HEAP_TYPE_DEFAULT
        },
        ..Default::default()
    };
    let flags = if upload {
        D3D12_RESOURCE_FLAG_NONE
    } else {
        D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS
    };
    let desc = buffer_desc(size, flags);
    let mut out: Option<ID3D12Resource> = None;
    // SAFETY: descriptions of a plain buffer.
    let made = unsafe {
        device.CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, state, None, &mut out)
    };
    if let Err(e) = made {
        tracing::warn!(size, upload, error = %e, "host ray tracing: no buffer for structures");
    }
    out
}

pub(crate) fn buffer_desc(size: u64, flags: D3D12_RESOURCE_FLAGS) -> D3D12_RESOURCE_DESC {
    D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: size.max(1),
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: flags,
        ..Default::default()
    }
}

/// The host's structures: its arenas, and what stands at each title
/// destination.
struct Host {
    dests: Arena,
    scratch: Arena,
    uploads: Arena,
    standing: HashMap<u64, Range>,
    /// The host's top levels, by the title's top level's destination.
    tops: HashMap<u64, Range>,
}

static HOST: Mutex<Option<Host>> = Mutex::new(None);

fn lock() -> MutexGuard<'static, Option<Host>> {
    HOST.lock().unwrap_or_else(|e| e.into_inner())
}

fn host_of(guard: &mut Option<Host>) -> &mut Host {
    guard.get_or_insert_with(|| Host {
        dests: Arena::new(
            D3D12_RESOURCE_STATE_RAYTRACING_ACCELERATION_STRUCTURE,
            DEST_MOST,
        ),
        scratch: Arena::new(D3D12_RESOURCE_STATE_UNORDERED_ACCESS, SCRATCH_MOST),
        uploads: Arena::uploads(UPLOAD_MOST),
        standing: HashMap::new(),
        tops: HashMap::new(),
    })
}

#[derive(Clone, Copy)]
enum Which {
    Dest,
    Scratch,
    Upload,
}

/// A range given back when dropped: handed to [`crate::host::retire`], so
/// once the submissions that may use it have finished. Never dropped with
/// [`HOST`] held.
struct Lent {
    range: Range,
    which: Which,
}

impl Drop for Lent {
    fn drop(&mut self) {
        let mut guard = lock();
        if let Some(h) = guard.as_mut() {
            match self.which {
                Which::Dest => h.dests.give(self.range),
                Which::Scratch => h.scratch.give(self.range),
                Which::Upload => h.uploads.give(self.range),
            }
        }
    }
}

const BUILT: usize = 0;
const REHYDRATED: usize = 1;
const GEOMETRIES: usize = 2;
const TRIANGLES: usize = 3;
const TOP: usize = 4;
const UPDATES: usize = 5;
const UNDECODABLE: usize = 6;
const REFUSED: usize = 7;
const NOT_SEEN: usize = 8;
const UNALIGNED: usize = 9;
const EMPTY: usize = 10;
const NO_LIST: usize = 11;
const NO_ROOM: usize = 12;
const REPLACED: usize = 13;
const DROPPED: usize = 14;
const INVALID: usize = 15;
const DECODED: usize = 16;
const PLAN_US: usize = 17;
const UPLOADED: usize = 18;
const TOPS_BUILT: usize = 19;
const INSTANCES: usize = 20;
const INSTANCES_MISSING: usize = 21;
const TOPS_REPLACED: usize = 22;
const TOPS_UNREAD: usize = 23;
static COUNTS: [AtomicU64; 24] = [const { AtomicU64::new(0) }; 24];

/// Instances of one top level the host builds at most (16 MB of them).
const MOST_INSTANCES: u32 = 1 << 18;

/// Whether `=1` builds top levels too (`VICTORY_HOST_RT_TOPS=0`: not).
fn tops_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_HOST_RT_TOPS").is_none_or(|v| v != "0"))
}

fn count(what: usize, n: u64) {
    COUNTS[what].fetch_add(n, Relaxed);
}

fn skipped(skip: Skip) {
    count(
        match skip {
            Skip::Top => TOP,
            Skip::Update => UPDATES,
            Skip::Undecodable => UNDECODABLE,
            Skip::Invalid => INVALID,
            Skip::Refused(_) => REFUSED,
            Skip::NotSeenByCard => NOT_SEEN,
            Skip::Unaligned => UNALIGNED,
            Skip::Empty => EMPTY,
        },
        1,
    );
}

/// A build call (`rehydrate`: a rehydrate call, 48-byte descriptions;
/// else 80-byte ones, the destination first, the inputs after it) on the
/// title's `list`: captured ([`capture`]) when asked, and with `=1` every
/// bottom level of it the host can build built by the host as well.
pub fn seen(list: usize, count_of: u32, descs: u64, rehydrate: bool) {
    if !crate::rt_report::on() || descs == 0 {
        return;
    }
    let stride = if rehydrate { 48 } else { 80 };
    let each = |f: &mut dyn FnMut(u64, u64)| {
        for i in 0..u64::from(count_of.min(4096)) {
            let d = descs + i * stride;
            if let Some(dest) = read::<u64>(d).filter(|&a| a != 0) {
                f(dest, d + 8);
            }
        }
    };
    if capture_dir().is_some() {
        each(&mut |_, inputs| capture(inputs));
    }
    if !crate::rt_report::builds() || list == 0 {
        return;
    }
    let Some(device) = crate::rt_report::device() else {
        return;
    };
    let started = std::time::Instant::now();
    let mut jobs = Vec::new();
    let mut dropped = Vec::new();
    let mut tops = Vec::new();
    each(&mut |dest, inputs| match plan(inputs) {
        Ok(job) => jobs.push((dest, job)),
        Err(Skip::Top) if tops_on() && !rehydrate => tops.push((dest, inputs)),
        Err(skip) => {
            skipped(skip);
            // A structure the title builds anew where the host's stood,
            // and the host does not build: the host's goes.
            if !matches!(skip, Skip::Update | Skip::Top) {
                dropped.push(dest);
            }
        }
    });
    count(PLAN_US, started.elapsed().as_micros() as u64);
    let mut gone = Vec::new();
    let mut ready = Vec::new();
    {
        let mut guard = lock();
        let h = host_of(&mut guard);
        for dest in dropped {
            if let Some(range) = h.standing.remove(&dest) {
                count(DROPPED, 1);
                gone.push(Lent {
                    range,
                    which: Which::Dest,
                });
            }
        }
        for (dest, mut job) in jobs {
            let [result, scratch] = sizes(&device, &job);
            if result == 0 {
                skipped(Skip::Refused(Refusal::Layout));
                continue;
            }
            let Ok(up) = job.upload(&device, &mut h.uploads) else {
                count(NO_ROOM, 1);
                continue;
            };
            let Some(d) = h.dests.take(&device, result) else {
                up.map(|u| h.uploads.give(u));
                count(NO_ROOM, 1);
                continue;
            };
            let Some(s) = h.scratch.take(&device, scratch) else {
                up.map(|u| h.uploads.give(u));
                h.dests.give(d.0);
                count(NO_ROOM, 1);
                continue;
            };
            ready.push((dest, job, d, s, up));
        }
    }
    let recorded = !ready.is_empty()
        && crate::external::record(list as crate::object::This, |rec| {
            let Ok(l) = rec.commands().cast::<ID3D12GraphicsCommandList4>() else {
                return false;
            };
            uav_barrier(&l);
            for (_, job, d, s, _) in &ready {
                record_one(&l, job, d.1, s.1);
            }
            uav_barrier(&l);
            true
        })
        .unwrap_or(false);
    {
        let mut guard = lock();
        let h = host_of(&mut guard);
        for (dest, job, d, s, up) in ready {
            if !recorded {
                h.dests.give(d.0);
                h.scratch.give(s.0);
                if let Some(u) = up {
                    h.uploads.give(u);
                }
                count(NO_LIST, 1);
                continue;
            }
            count(if rehydrate { REHYDRATED } else { BUILT }, 1);
            count(GEOMETRIES, job.descs.len() as u64);
            count(TRIANGLES, job.triangles);
            count(DECODED, job.decoded);
            count(UPLOADED, job.upload_bytes());
            gone.push(Lent {
                range: s.0,
                which: Which::Scratch,
            });
            if let Some(u) = up {
                gone.push(Lent {
                    range: u,
                    which: Which::Upload,
                });
            }
            if let Some(range) = h.standing.insert(dest, d.0) {
                count(REPLACED, 1);
                gone.push(Lent {
                    range,
                    which: Which::Dest,
                });
            }
        }
    }
    if !tops.is_empty() {
        build_tops(list, &device, tops, &mut gone);
    }
    for lent in gone {
        crate::host::retire(lent);
    }
    report();
}

/// The top levels of one build call (destination, inputs), built by the
/// host after the call's bottom levels, behind a barrier, from the title's
/// instances as they are at its call ([`instances::translate`] against the
/// bottom levels standing now). One host top level per title destination;
/// the one before is given back through `gone`. An update is built whole.
fn build_tops(list: usize, device: &ID3D12Device5, tops: Vec<(u64, u64)>, gone: &mut Vec<Lent>) {
    let mut read_ones = Vec::new();
    for (dest, inputs) in tops {
        let Ok(h) = header(inputs) else {
            skipped(Skip::Refused(Refusal::Unreadable));
            continue;
        };
        if h.count > MOST_INSTANCES {
            skipped(Skip::Empty);
            continue;
        }
        let src = if h.count == 0 {
            Vec::new()
        } else {
            let Some(src) = read_title(h.descs, u64::from(h.count) * INSTANCE as u64) else {
                count(TOPS_UNREAD, 1);
                continue;
            };
            src
        };
        read_ones.push((dest, h.flags & !UPDATE, h.count, src));
    }
    let mut ready = Vec::new();
    {
        let mut guard = lock();
        let h = host_of(&mut guard);
        for (dest, flags, n, src) in read_ones {
            let (translated, missing) =
                instances::translate(&src, |at| h.standing.get(&at).map(|r| h.dests.gpu(*r)));
            let [result, scratch] = top_sizes(device, flags, n);
            if result == 0 {
                skipped(Skip::Refused(Refusal::Layout));
                continue;
            }
            let up = if translated.is_empty() {
                None
            } else {
                let Some(u) = h.uploads.take(device, translated.len() as u64) else {
                    count(NO_ROOM, 1);
                    continue;
                };
                h.uploads.write(u.0, 0, &translated);
                Some(u)
            };
            let Some(d) = h.dests.take(device, result) else {
                up.map(|u| h.uploads.give(u.0));
                count(NO_ROOM, 1);
                continue;
            };
            let Some(s) = h.scratch.take(device, scratch) else {
                up.map(|u| h.uploads.give(u.0));
                h.dests.give(d.0);
                count(NO_ROOM, 1);
                continue;
            };
            ready.push((dest, flags, n, missing, d, s, up));
        }
    }
    let recorded = !ready.is_empty()
        && crate::external::record(list as crate::object::This, |rec| {
            let Ok(l) = rec.commands().cast::<ID3D12GraphicsCommandList4>() else {
                return false;
            };
            uav_barrier(&l);
            for &(_, flags, n, _, d, s, up) in &ready {
                record_top(&l, flags, n, up.map_or(0, |u| u.1), d.1, s.1);
            }
            uav_barrier(&l);
            true
        })
        .unwrap_or(false);
    let mut guard = lock();
    let h = host_of(&mut guard);
    for (dest, _, n, missing, d, s, up) in ready {
        if !recorded {
            h.dests.give(d.0);
            h.scratch.give(s.0);
            up.map(|u| h.uploads.give(u.0));
            count(NO_LIST, 1);
            continue;
        }
        count(TOPS_BUILT, 1);
        count(INSTANCES, u64::from(n));
        count(INSTANCES_MISSING, missing);
        gone.push(Lent {
            range: s.0,
            which: Which::Scratch,
        });
        if let Some(u) = up {
            gone.push(Lent {
                range: u.0,
                which: Which::Upload,
            });
        }
        if let Some(range) = h.tops.insert(dest, d.0) {
            count(TOPS_REPLACED, 1);
            gone.push(Lent {
                range,
                which: Which::Dest,
            });
        }
    }
}

/// The host address of the host's top level standing for the title's built
/// at `title` (the address a structure view of the title's names).
pub(crate) fn top_at(title: u64) -> Option<u64> {
    let guard = lock();
    let h = guard.as_ref()?;
    let range = *h.tops.get(&title)?;
    Some(h.dests.gpu(range)).filter(|&a| a != 0)
}

/// The host address of a top level of no instances, built once on a queue
/// of its own and waited for: what a query traces where the host has no
/// top level for the title's view (a query against an address that holds
/// none is undefined).
pub(crate) fn empty_top() -> Option<u64> {
    static EMPTY: Mutex<Option<Option<(ID3D12Resource, u64)>>> = Mutex::new(None);
    let mut empty = EMPTY.lock().unwrap_or_else(|e| e.into_inner());
    if empty.is_none() {
        let made = crate::rt_report::device().and_then(|d| build_empty(&d));
        if made.is_none() {
            tracing::warn!("host ray tracing: no empty top level; queries without one are left out");
        }
        *empty = Some(made);
    }
    empty.as_ref()?.as_ref().map(|e| e.1)
}

fn build_empty(device: &ID3D12Device5) -> Option<(ID3D12Resource, u64)> {
    let [result, scratch] = top_sizes(device, 0, 0);
    let base: ID3D12Device = device.cast().ok()?;
    let dest = buffer(
        &base,
        result.max(256),
        false,
        D3D12_RESOURCE_STATE_RAYTRACING_ACCELERATION_STRUCTURE,
    )?;
    let scratch = buffer(
        &base,
        scratch.max(256),
        false,
        D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
    )?;
    // SAFETY: D3D12 calls with descriptions that outlive them; the scratch
    // lives until the fence says the build is done.
    unsafe {
        let queue: ID3D12CommandQueue = device
            .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
                ..Default::default()
            })
            .ok()?;
        let alloc: ID3D12CommandAllocator = device
            .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)
            .ok()?;
        let list: ID3D12GraphicsCommandList4 = device
            .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, None)
            .ok()?;
        let at = dest.GetGPUVirtualAddress();
        record_top(&list, 0, 0, 0, at, scratch.GetGPUVirtualAddress());
        list.Close().ok()?;
        queue.ExecuteCommandLists(&[Some(list.cast().ok()?)]);
        let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).ok()?;
        queue.Signal(&fence, 1).ok()?;
        let started = std::time::Instant::now();
        while fence.GetCompletedValue() < 1 {
            if device.GetDeviceRemovedReason().is_err() || started.elapsed().as_secs() >= 5 {
                // (the scratch then stays: the GPU may still use it)
                std::mem::forget(scratch);
                return None;
            }
            std::thread::yield_now();
        }
        Some((dest, at))
    }
}

/// Every 10 s: what the host built, what it left out and why, and its
/// memory.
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
    let (standing, tops, used, dests, scratch_used, scratch, uploads) = {
        let guard = lock();
        guard.as_ref().map_or((0, 0, 0, 0, 0, 0, 0), |h| {
            (
                h.standing.len(),
                h.tops.len(),
                h.dests.used(),
                h.dests.bytes(),
                h.scratch.used(),
                h.scratch.bytes(),
                h.uploads.bytes(),
            )
        })
    };
    let c = COUNTS.each_ref().map(|n| n.load(Relaxed));
    let mb = |b: u64| b >> 20;
    tracing::info!(
        built = c[BUILT],
        rehydrated = c[REHYDRATED],
        geometries = c[GEOMETRIES],
        decoded = c[DECODED],
        triangles = c[TRIANGLES],
        standing,
        tops_built = c[TOPS_BUILT],
        tops_standing = tops,
        tops_replaced = c[TOPS_REPLACED],
        tops_unread = c[TOPS_UNREAD],
        instances = c[INSTANCES],
        instances_without_host_bottom = c[INSTANCES_MISSING],
        structures_mb = mb(used),
        structure_buffers_mb = mb(dests),
        scratch_mb = mb(scratch_used),
        scratch_buffers_mb = mb(scratch),
        upload_buffers_mb = mb(uploads),
        uploaded_mb = mb(c[UPLOADED]),
        reading_and_decoding_ms = c[PLAN_US] / 1000,
        left_top = c[TOP],
        left_update = c[UPDATES],
        left_undecodable = c[UNDECODABLE],
        left_invalid = c[INVALID],
        left_refused = c[REFUSED],
        left_not_seen_by_card = c[NOT_SEEN],
        left_unaligned = c[UNALIGNED],
        left_empty = c[EMPTY],
        left_no_list = c[NO_LIST],
        left_no_room = c[NO_ROOM],
        replaced = c[REPLACED],
        dropped = c[DROPPED],
        "host ray tracing: bottom levels the host built as well (VICTORY_HOST_RT=1; counts since the start)"
    );
}

/// `VICTORY_HOST_RT_CAPTURE=<dir>`: where captured bottom levels go.
fn capture_dir() -> Option<&'static PathBuf> {
    static DIR: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
    DIR.get_or_init(|| {
        let dir = PathBuf::from(std::env::var_os("VICTORY_HOST_RT_CAPTURE")?);
        let made = std::fs::create_dir_all(&dir);
        tracing::info!(dir = %dir.display(), ok = made.is_ok(), "host ray tracing: bottom levels captured (VICTORY_HOST_RT_CAPTURE)");
        made.ok().map(|()| dir)
    })
    .as_ref()
}

/// Bottom levels captured at most, their bytes at most, and one buffer's
/// (or one level's) at most.
const CAPTURE_MOST: u64 = 300;
const CAPTURE_BYTES: u64 = 256 << 20;
const CAPTURE_ONE: u64 = 32 << 20;
static CAPTURED: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// Writes the bottom level of the inputs at `inputs`, with its buffers'
/// bytes as the title memory holds them now (packed and quantised ones as
/// they are), when the host would read them all.
fn capture(inputs: u64) {
    if CAPTURED[0].load(Relaxed) >= CAPTURE_MOST || CAPTURED[1].load(Relaxed) >= CAPTURE_BYTES {
        return;
    }
    let Some(dir) = capture_dir() else {
        return;
    };
    let Ok(h) = header(inputs) else {
        return;
    };
    if h.top || h.flags & UPDATE != 0 || h.count == 0 || h.count > MOST_GEOMETRIES {
        return;
    }
    let mut geometries = Vec::new();
    let mut bytes = 0;
    for i in 0..u64::from(h.count) {
        let Ok((g, raw)) = take_geometry(h.descs + i * 56, true) else {
            return;
        };
        let blobs = raw.map(|b| match b {
            Buffer::Bytes(b) => b,
            _ => Vec::new(),
        });
        bytes += blobs.iter().map(|b| b.len() as u64).sum::<u64>();
        if bytes > CAPTURE_ONE {
            return;
        }
        geometries.push((g, blobs));
    }
    let n = CAPTURED[0].fetch_add(1, Relaxed);
    if n >= CAPTURE_MOST {
        return;
    }
    CAPTURED[1].fetch_add(bytes, Relaxed);
    let _ = std::fs::write(
        dir.join(format!("{n:04}.vrt")),
        encode(h.flags, &geometries),
    );
}

const MAGIC: &[u8; 4] = b"VRT1";

/// A captured bottom level: `VRT1`, flags, count, then each geometry's
/// fields (its transform and corner swap in bits 0 and 1 of one word) and
/// its transform's, index buffer's and vertex buffer's bytes (each a
/// length, then the bytes; little-endian).
pub(crate) fn encode(flags: u32, geometries: &[(Geometry, [Vec<u8>; 3])]) -> Vec<u8> {
    let mut out = MAGIC.to_vec();
    out.extend(flags.to_le_bytes());
    out.extend((geometries.len() as u32).to_le_bytes());
    for (g, blobs) in geometries {
        for v in [
            g.flags,
            g.index_format,
            g.vertex_format,
            g.indices,
            g.vertices,
            u32::from(g.transform) | u32::from(g.swap) << 1,
        ] {
            out.extend(v.to_le_bytes());
        }
        out.extend(g.stride.to_le_bytes());
        for b in blobs {
            out.extend((b.len() as u64).to_le_bytes());
            out.extend(b);
        }
    }
    out
}

// (Read back by the probe and the tests only.)
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) type Captured = (u32, Vec<(Geometry, [Vec<u8>; 3])>);

// (Read back by the probe and the tests only.)
#[cfg_attr(not(test), allow(dead_code))]
fn take<'a>(bytes: &'a [u8], at: &mut usize, n: usize) -> Option<&'a [u8]> {
    let s = bytes.get(*at..at.checked_add(n)?)?;
    *at += n;
    Some(s)
}

// (Read back by the probe and the tests only.)
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn decode(bytes: &[u8]) -> Option<Captured> {
    let mut at = 0usize;
    let mut take = |n: usize| take(bytes, &mut at, n);
    if take(4)? != MAGIC {
        return None;
    }
    let word = |s: &[u8]| u32::from_le_bytes(s.try_into().unwrap());
    let long = |s: &[u8]| u64::from_le_bytes(s.try_into().unwrap());
    let flags = word(take(4)?);
    let count = word(take(4)?);
    let mut geometries = Vec::new();
    for _ in 0..count {
        let mut v = [0u32; 6];
        for x in &mut v {
            *x = word(take(4)?);
        }
        let stride = long(take(8)?);
        let mut blobs: [Vec<u8>; 3] = Default::default();
        for b in &mut blobs {
            let len = long(take(8)?) as usize;
            *b = take(len)?.to_vec();
        }
        geometries.push((
            Geometry {
                flags: v[0],
                index_format: v[1],
                vertex_format: v[2],
                indices: v[3],
                vertices: v[4],
                transform: v[5] & 1 != 0,
                swap: v[5] & 2 != 0,
                stride,
            },
            blobs,
        ));
    }
    Some((flags, geometries))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plain() -> Geometry {
        Geometry {
            flags: 1,
            transform: false,
            index_format: 57,
            vertex_format: 6,
            indices: 6,
            vertices: 4,
            stride: 16,
            swap: false,
        }
    }

    #[test]
    fn ranges_are_taken_first_fit_and_joined_when_given_back() {
        let mut s = Spaces::new(1024);
        assert_eq!(s.take(256), Some(0));
        assert_eq!(s.take(256), Some(256));
        assert_eq!(s.take(512), Some(512));
        assert_eq!(s.take(1), None);
        s.give(256, 256);
        s.give(0, 256);
        assert_eq!(s.free(), 512);
        assert_eq!(s.take(512), Some(0));
        s.give(512, 512);
        s.give(0, 512);
        assert_eq!(s.free.len(), 1);
        assert_eq!(s.take(1024), Some(0));
    }

    #[test]
    fn a_geometry_reads_its_buffers_bytes_and_no_more() {
        assert_eq!(lengths(&plain()), Some([0, 12, 3 * 16 + 12]));
        let g = Geometry {
            transform: true,
            index_format: 0,
            vertex_format: 10,
            stride: 8,
            ..plain()
        };
        assert_eq!(lengths(&g), Some([48, 0, 3 * 8 + 8]));
        let none = Geometry {
            vertices: 0,
            ..plain()
        };
        assert_eq!(lengths(&none), Some([0, 12, 0]));
        assert_eq!(
            lengths(&Geometry {
                index_format: 99,
                ..plain()
            }),
            None
        );
    }

    #[test]
    fn the_host_builds_from_the_cards_addresses() {
        let raw = [Buffer::None, Buffer::Card(0x1000), Buffer::Card(0x2000)];
        let r = prepare(&plain(), raw).unwrap();
        // SAFETY: a triangles description, made above.
        let t = unsafe { r.desc.Anonymous.Triangles };
        assert_eq!(
            (t.IndexBuffer, t.VertexBuffer.StartAddress),
            (0x1000, 0x2000)
        );
        assert_eq!((t.IndexCount, t.VertexCount, t.Transform3x4), (6, 4, 0));
        assert!(r.uploads.iter().all(Option::is_none));
        let odd = [Buffer::None, Buffer::Card(0x1001), Buffer::Card(0x2000)];
        assert_eq!(prepare(&plain(), odd).err(), Some(Skip::Unaligned));
    }

    /// A packed index buffer of one block at base 0 and two triangles.
    fn packed(corners: [[u32; 3]; 2]) -> Vec<u8> {
        let mut b = Vec::new();
        b.extend(1u32.to_le_bytes());
        b.extend(2u32.to_le_bytes());
        b.extend(0u32.to_le_bytes());
        b.extend([0u8; 16]);
        for c in corners {
            b.extend((c[0] | c[1] << 7 | c[2] << 14).to_le_bytes());
        }
        for v in [0u16, 1, 2, 3] {
            b.extend(v.to_le_bytes());
        }
        b
    }

    #[test]
    fn packed_indices_are_decoded_and_checked_against_the_vertices() {
        let g = Geometry {
            index_format: 53,
            swap: true,
            ..plain()
        };
        let raw = |b: Vec<u8>| [Buffer::None, Buffer::Bytes(b), Buffer::Card(0x2000)];
        let r = prepare(&g, raw(packed([[0, 1, 2], [2, 1, 3]]))).unwrap();
        assert!(r.decoded);
        let want: Vec<u8> = [2u16, 1, 0, 3, 1, 2]
            .iter()
            .flat_map(|i| i.to_le_bytes())
            .collect();
        assert_eq!(r.uploads[1].as_deref(), Some(&want[..]));
        // SAFETY: a triangles description, made above.
        let t = unsafe { r.desc.Anonymous.Triangles };
        assert_eq!((t.IndexBuffer, t.IndexCount), (0, 6));
        let few = Geometry { vertices: 3, ..g };
        assert_eq!(
            prepare(&few, raw(packed([[0, 1, 2], [2, 1, 3]]))).err(),
            Some(Skip::Invalid)
        );
        let cut = packed([[0, 1, 2], [2, 1, 3]])[..40].to_vec();
        assert_eq!(prepare(&g, raw(cut)).err(), Some(Skip::Undecodable));
        let on_card = [Buffer::None, Buffer::Card(0x1000), Buffer::Card(0x2000)];
        assert_eq!(prepare(&g, on_card).err(), Some(Skip::Undecodable));
    }

    #[test]
    fn quantised_positions_are_decoded_to_three_floats() {
        let g = Geometry {
            vertex_format: 16,
            vertices: 1,
            index_format: 0,
            indices: 0,
            stride: 8,
            ..plain()
        };
        let mut b = vec![0u8; 32];
        b[12..16].copy_from_slice(&2u32.to_le_bytes());
        for (i, f) in [1.0f32, 1.0, 1.0].iter().enumerate() {
            b[16 + 4 * i..20 + 4 * i].copy_from_slice(&f.to_bits().to_le_bytes());
        }
        b.extend((5u32 << 8).to_le_bytes());
        b.extend((9u32 << 16).to_le_bytes());
        let r = prepare(&g, [Buffer::None, Buffer::None, Buffer::Bytes(b)]).unwrap();
        let want: Vec<u8> = [5.0f32, 0.0, 9.0]
            .iter()
            .flat_map(|x| x.to_le_bytes())
            .collect();
        assert_eq!(r.uploads[2].as_deref(), Some(&want[..]));
        // SAFETY: a triangles description, made above.
        let t = unsafe { r.desc.Anonymous.Triangles };
        assert_eq!(t.VertexBuffer.StrideInBytes, 12);
    }

    #[test]
    fn updates_and_top_levels_are_left_to_the_dll() {
        let mut inputs = [0u8; 24];
        assert_eq!(plan(inputs.as_ptr() as u64).err(), Some(Skip::Top));
        inputs[0..4].copy_from_slice(&1u32.to_le_bytes());
        inputs[4..8].copy_from_slice(&(UPDATE | 2).to_le_bytes());
        inputs[8..12].copy_from_slice(&1u32.to_le_bytes());
        assert_eq!(plan(inputs.as_ptr() as u64).err(), Some(Skip::Update));
        inputs[4..8].copy_from_slice(&2u32.to_le_bytes());
        inputs[8..12].copy_from_slice(&0u32.to_le_bytes());
        assert_eq!(plan(inputs.as_ptr() as u64).err(), Some(Skip::Empty));
    }

    #[test]
    fn a_geometrys_buffers_are_read_where_the_title_puts_them() {
        let mut g = [0u8; 56];
        g[8..16].copy_from_slice(&0x10u64.to_le_bytes());
        g[32..40].copy_from_slice(&0x20u64.to_le_bytes());
        g[40..48].copy_from_slice(&0x30u64.to_le_bytes());
        assert_eq!(buffers(g.as_ptr() as u64), Some([0x10, 0x20, 0x30]));
    }

    #[test]
    fn a_capture_reads_back_as_written() {
        let blobs = [vec![], vec![1, 2, 3, 4], vec![9; 60]];
        let g = Geometry {
            swap: true,
            transform: true,
            ..plain()
        };
        let bytes = encode(2, &[(g, blobs.clone())]);
        let (flags, back) = decode(&bytes).unwrap();
        assert_eq!(flags, 2);
        assert_eq!(back, vec![(g, blobs)]);
        assert!(decode(&bytes[..bytes.len() - 1]).is_none());
        assert!(decode(b"VRT0").is_none());
    }

    /// What the probe saw of the captures' decoded geometries.
    #[derive(Default, Debug)]
    struct Seen {
        packed: u64,
        quantised: u64,
        /// Packed buffers whose triangle dwords are fewer than the
        /// geometry's triangles (the rest become 0 0 0).
        short_of_triangles: u64,
        degenerate: u64,
        triangles: u64,
        unused_vertices: u64,
        vertices: u64,
        /// Quantised positions outside the box their header allows.
        outside_box: u64,
        low: [f32; 3],
        high: [f32; 3],
    }

    impl Seen {
        fn look(&mut self, g: &Geometry, blobs: &[Vec<u8>; 3], ready: &Ready) {
            let indices: Option<Vec<u32>> = ready.uploads[1].as_ref().map(|b| {
                b.chunks_exact(2)
                    .map(|c| u32::from(u16::from_le_bytes([c[0], c[1]])))
                    .collect()
            });
            if g.index_format == 53 {
                self.packed += 1;
                let words = u32::from_le_bytes(blobs[1][4..8].try_into().unwrap());
                self.short_of_triangles += u64::from(words < g.indices / 3);
            }
            if let Some(ix) = indices.filter(|_| g.index_format == 53) {
                let mut used = vec![false; g.vertices as usize];
                for t in ix.chunks_exact(3) {
                    self.triangles += 1;
                    self.degenerate += u64::from(t[0] == t[1] || t[1] == t[2] || t[0] == t[2]);
                    for &i in t {
                        used[i as usize] = true;
                    }
                }
                self.vertices += u64::from(g.vertices);
                self.unused_vertices += used.iter().filter(|u| !**u).count() as u64;
            }
            if g.vertex_format == 16
                && let Some(b) = &ready.uploads[2]
            {
                self.quantised += 1;
                let (low, high) = decode::header_box(&blobs[2]).unwrap();
                for p in b.chunks_exact(12) {
                    let p: [f32; 3] = std::array::from_fn(|i| {
                        f32::from_le_bytes(p[4 * i..4 * i + 4].try_into().unwrap())
                    });
                    let slack = |i: usize| 1e-3 * (high[i] - low[i]).abs().max(1.0);
                    self.outside_box += u64::from(
                        (0..3).any(|i| p[i] < low[i] - slack(i) || p[i] > high[i] + slack(i)),
                    );
                    for i in 0..3 {
                        self.low[i] = self.low[i].min(p[i]);
                        self.high[i] = self.high[i].max(p[i]);
                    }
                }
            }
        }
    }

    /// Builds the bottom levels a run captured (`VICTORY_HOST_RT_CAPTURE`)
    /// on the PC's GPU with this module's code: each from its buffers'
    /// bytes, uploaded (packed and quantised ones decoded as in the game),
    /// 16 to a submission, and each one's size as the card tells it
    /// afterwards. The decoded ones are looked at: indices against the
    /// vertices and the packed header's triangle count, positions against
    /// the box their header allows.
    /// On the GPU: a top level of none is built, and the host's top level
    /// of a title's address is found by that address and no other.
    #[test]
    #[ignore = "needs the PC's GPU"]
    fn top_levels_are_found_by_the_titles_address_or_are_empty() {
        use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0;
        let mut device: Option<ID3D12Device> = None;
        // SAFETY: plain device creation.
        unsafe { D3D12CreateDevice(None, D3D_FEATURE_LEVEL_12_0, &mut device) }.unwrap();
        let device = device.unwrap();
        let (_empty, at) = build_empty(&device.cast().unwrap()).expect("an empty top level");
        assert_ne!(at, 0);
        assert_eq!(at % 256, 0, "structures begin on 256 bytes");
        let title = 0x7_1234_5600;
        let gpu = {
            let mut guard = lock();
            let h = host_of(&mut guard);
            let (range, gpu) = h.dests.take(&device, 4096).unwrap();
            h.tops.insert(title, range);
            gpu
        };
        assert_eq!(top_at(title), Some(gpu));
        assert_eq!(top_at(title + 0x100), None);
        let mut guard = lock();
        let h = guard.as_mut().unwrap();
        let range = h.tops.remove(&title).unwrap();
        h.dests.give(range);
    }

    #[test]
    #[ignore = "needs the PC's GPU and a capture: VICTORY_HOST_RT_PROBE=<dir>"]
    fn probe_builds_captured_bottom_levels() {
        use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0;
        let Some(dir) = std::env::var_os("VICTORY_HOST_RT_PROBE") else {
            return;
        };
        let mut files: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().is_some_and(|x| x == "vrt"))
            .collect();
        files.sort();
        let mut device: Option<ID3D12Device> = None;
        // SAFETY: plain device creation.
        unsafe { D3D12CreateDevice(None, D3D_FEATURE_LEVEL_12_0, &mut device) }.unwrap();
        let device = device.unwrap();
        let d5: ID3D12Device5 = device.cast().unwrap();
        let mut seen = Seen {
            low: [f32::MAX; 3],
            high: [f32::MIN; 3],
            ..Default::default()
        };
        let mut why: BTreeMap<String, u64> = BTreeMap::new();
        // SAFETY: plain object creation and use of one list on one thread;
        // every buffer named lives until the fence says the card is done.
        unsafe {
            let queue: ID3D12CommandQueue = device
                .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                    Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
                    ..Default::default()
                })
                .unwrap();
            let allocator: ID3D12CommandAllocator = device
                .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)
                .unwrap();
            let list: ID3D12GraphicsCommandList4 = device
                .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None)
                .unwrap();
            let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
            let mut dests = Arena::new(
                D3D12_RESOURCE_STATE_RAYTRACING_ACCELERATION_STRUCTURE,
                DEST_MOST,
            );
            let mut scratch = Arena::new(D3D12_RESOURCE_STATE_UNORDERED_ACCESS, SCRATCH_MOST);
            let mut uploads = Arena::uploads(1 << 30);
            let n = files.len() as u64 + 1;
            let mut bottoms: Vec<u64> = Vec::new();
            let (post, _) = {
                let mut posts = Arena::new(D3D12_RESOURCE_STATE_UNORDERED_ACCESS, 1 << 30);
                let (r, _) = posts.take(&device, 8 * n).unwrap();
                (posts.buffer(r).unwrap().clone(), posts)
            };
            let readback = {
                let heap = D3D12_HEAP_PROPERTIES {
                    Type: D3D12_HEAP_TYPE_READBACK,
                    ..Default::default()
                };
                let mut out: Option<ID3D12Resource> = None;
                device
                    .CreateCommittedResource(
                        &heap,
                        D3D12_HEAP_FLAG_NONE,
                        &buffer_desc(8 * n, D3D12_RESOURCE_FLAG_NONE),
                        D3D12_RESOURCE_STATE_COPY_DEST,
                        None,
                        &mut out,
                    )
                    .unwrap();
                out.unwrap()
            };
            let mut fenced = 0u64;
            let mut wait = |list: &ID3D12GraphicsCommandList4| {
                list.Close().unwrap();
                queue.ExecuteCommandLists(&[Some(list.cast::<ID3D12CommandList>().unwrap())]);
                fenced += 1;
                queue.Signal(&fence, fenced).unwrap();
                fence
                    .SetEventOnCompletion(fenced, windows::Win32::Foundation::HANDLE::default())
                    .unwrap();
                allocator.Reset().unwrap();
                list.Reset(&allocator, None).unwrap();
            };
            let (mut built, mut left, mut geometries, mut decoded, mut triangles, mut host_bytes) =
                (0u64, 0u64, 0u64, 0u64, 0u64, 0u64);
            let mut held = Vec::new();
            let mut ms = 0f64;
            let mut batch = std::time::Instant::now();
            for (i, path) in files.iter().enumerate() {
                let (flags, captured) = decode(&std::fs::read(path).unwrap()).unwrap();
                let mut job = Job::new(flags);
                let mut refused = None;
                for (g, blobs) in &captured {
                    let raw = blobs.clone().map(|b| {
                        if b.is_empty() {
                            Buffer::None
                        } else {
                            Buffer::Bytes(b)
                        }
                    });
                    match prepare(g, raw) {
                        Ok(ready) => {
                            seen.look(g, blobs, &ready);
                            job.add(g, ready);
                        }
                        Err(e) => refused = Some(e),
                    }
                }
                if let Some(e) = refused {
                    *why.entry(format!("{e:?}")).or_default() += 1;
                    left += 1;
                    continue;
                }
                geometries += job.descs.len() as u64;
                decoded += job.decoded;
                triangles += job.triangles;
                let up = job.upload(&device, &mut uploads).unwrap();
                let [result, need] = sizes(&d5, &job);
                let (Some(d), Some(s)) = (dests.take(&device, result), scratch.take(&device, need))
                else {
                    *why.entry("no room".into()).or_default() += 1;
                    left += 1;
                    continue;
                };
                host_bytes += d.0.len;
                record_one(&list, &job, d.1, s.1);
                uav_barrier(&list);
                let info = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_POSTBUILD_INFO_DESC {
                    DestBuffer: post.GetGPUVirtualAddress() + 8 * i as u64,
                    InfoType: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_POSTBUILD_INFO_CURRENT_SIZE,
                };
                list.EmitRaytracingAccelerationStructurePostbuildInfo(&info, &[d.1]);
                bottoms.push(d.1);
                held.push((s.0, up));
                built += 1;
                if held.len() == 16 {
                    wait(&list);
                    ms += batch.elapsed().as_secs_f64() * 1e3;
                    for (s, up) in held.drain(..) {
                        scratch.give(s);
                        if let Some(u) = up {
                            uploads.give(u);
                        }
                    }
                    batch = std::time::Instant::now();
                }
            }
            // A top level over every bottom level built: one instance a
            // bottom level as the title would write it (a title address
            // the host's stands for, flags with 0xC0 set), and one more
            // naming an address where nothing stands.
            let title = |k: usize| 0x7_0000_0000u64 + 0x1000 * k as u64;
            let mut src = Vec::new();
            for k in 0..=bottoms.len() {
                let mut i = [0u8; instances::INSTANCE];
                for (row, at) in [0usize, 20, 40].into_iter().enumerate() {
                    i[at..at + 4].copy_from_slice(&1.0f32.to_le_bytes());
                    i[12 + 16 * row..16 + 16 * row]
                        .copy_from_slice(&(4.0 * k as f32).to_le_bytes());
                }
                i[51] = 0xFF;
                i[55] = 0xC0;
                i[56..].copy_from_slice(&title(k).to_le_bytes());
                src.extend(i);
            }
            let (translated, missing) = instances::translate(&src, |at| {
                let k = ((at - 0x7_0000_0000) / 0x1000) as usize;
                bottoms.get(k).copied()
            });
            let count = (translated.len() / instances::INSTANCE) as u32;
            let mut top_job = Job::new(0);
            top_job.uploads.push((0, 0, translated));
            top_job
                .descs
                .push(D3D12_RAYTRACING_GEOMETRY_DESC::default());
            let up = top_job.upload(&device, &mut uploads).unwrap().unwrap();
            // SAFETY: the stand-in description took the instances' address.
            let at = top_job.descs[0].Anonymous.Triangles.Transform3x4;
            let [result, need] = top_sizes(&d5, 0, count);
            let (d, s) = (
                dests.take(&device, result).unwrap(),
                scratch.take(&device, need).unwrap(),
            );
            record_top(&list, 0, count, at, d.1, s.1);
            uav_barrier(&list);
            list.EmitRaytracingAccelerationStructurePostbuildInfo(
                &D3D12_RAYTRACING_ACCELERATION_STRUCTURE_POSTBUILD_INFO_DESC {
                    DestBuffer: post.GetGPUVirtualAddress() + 8 * (n - 1),
                    InfoType: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_POSTBUILD_INFO_CURRENT_SIZE,
                },
                &[d.1],
            );
            let _ = up;
            list.ResourceBarrier(&[D3D12_RESOURCE_BARRIER {
                Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
                Anonymous: D3D12_RESOURCE_BARRIER_0 {
                    Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                        pResource: std::mem::ManuallyDrop::new(Some(post.clone())),
                        Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                        StateBefore: D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                        StateAfter: D3D12_RESOURCE_STATE_COPY_SOURCE,
                    }),
                },
                ..Default::default()
            }]);
            list.CopyBufferRegion(&readback, 0, &post, 0, 8 * n);
            wait(&list);
            ms += batch.elapsed().as_secs_f64() * 1e3;
            let removed = device.GetDeviceRemovedReason();
            let mut cpu = std::ptr::null_mut();
            readback.Map(0, None, Some(&mut cpu)).unwrap();
            let told = std::slice::from_raw_parts(cpu.cast::<u64>(), n as usize).to_vec();
            readback.Unmap(0, None);
            let zero = told.iter().take(files.len()).filter(|&&s| s == 0).count() as u64;
            let top_size = told[files.len()];
            println!(
                "probe: top level of {count} instances ({missing} naming no host bottom level): {} KB as the card tells, prebuild {} KB",
                top_size >> 10,
                result >> 10
            );
            assert_eq!(missing, 1);
            assert!(top_size > 0);
            println!(
                "probe: {} files, built {built}, left out {left} {why:?}, geometries {geometries} \
                 (decoded {decoded}), triangles {triangles}, host {} MB (as the card tells: {} MB), \
                 size 0 told {zero} (left out ones count too), {ms:.1} ms with uploads and waits, \
                 structure buffers {} MB, scratch buffers {} MB, upload buffers {} MB, removed {removed:?}",
                files.len(),
                host_bytes >> 20,
                told.iter().sum::<u64>() >> 20,
                dests.bytes() >> 20,
                scratch.bytes() >> 20,
                uploads.bytes() >> 20,
            );
            println!("probe: decoded geometries: {seen:?}");
            assert!(removed.is_ok());
            assert!(built > 0);
            assert_eq!(zero, left);
        }
    }
}
