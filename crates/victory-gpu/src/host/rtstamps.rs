//! Diagnostics: how long the card works on each compute dispatch, by its own
//! timestamps (`VICTORY_RT_STAMPS=1`, diagnostics builds; for the ray-tracing port
//! (`crate::port_rt`)). A timestamp goes in front of and behind every
//! dispatch the title records (direct and indirect), and the pair is read
//! back some frames later. The sums are kept by pipeline and by kind: a stage
//! of the ray-tracing structure builder, a program that walks the structures
//! (it reads title memory by address), and the others.
//!
//! What a pair measures: from the moment the work ahead of the first stamp
//! was done to the moment the dispatch's was. Work of other queues that runs
//! at the same time is in it; a dispatch that overlaps the one ahead of it is
//! counted from the end of that one. Sums of many dispatches are the card's
//! time on them to within that.

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use windows::Win32::Graphics::Direct3D12::*;

use super::Host;

/// Pairs of stamps in the ring: they are read long before they come round.
const PAIRS: usize = 1 << 17;

/// What kind of dispatch a pair is of.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub(crate) enum Kind {
    /// A stage of the structure builder.
    Builder,
    /// A program that reads title memory by address (walks the structures).
    Walks,
    /// Any other compute dispatch.
    Other,
    /// A draw (`VICTORY_DRAW_STAMPS=1`): kept by its pipeline like the
    /// dispatches.
    Draws,
    /// The work between two of the title's barriers (`VICTORY_PASS_STAMPS=1`),
    /// kept by its first pipeline.
    Passes,
    /// As [`Kind::Passes`], in a list the title records for its compute queue (not
    /// counted among those).
    ComputePasses,
}

thread_local! {
    /// The list type of the title list whose calls this thread is translating now
    /// (`crate::list::with_state`): 0 direct, 2 compute, 3 copy.
    pub(crate) static LIST_KIND: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Kind::Builder => "the structure builder",
            Kind::Walks => "programs that walk the structures",
            Kind::Other => "other dispatches",
            Kind::Draws => "draws",
            Kind::Passes => "passes between barriers",
            Kind::ComputePasses => "passes in compute-queue lists",
        }
    }
}

struct Ring {
    heap: ID3D12QueryHeap,
    back: ID3D12Resource,
    /// The mapping of `back`: two tick counts a pair.
    data: usize,
    ticks_per_ms: f64,
}

// SAFETY: free-threaded objects, and a mapping read and cleared behind a lock.
unsafe impl Send for Ring {}
// SAFETY: as above.
unsafe impl Sync for Ring {}

static RING: std::sync::OnceLock<Option<Ring>> = std::sync::OnceLock::new();
static NEXT: AtomicU64 = AtomicU64::new(0);

/// A pair of stamps asked for and not read yet.
struct Pending {
    pair: usize,
    kind: Kind,
    /// The pipeline (its state object's address) and its name.
    pso: usize,
    frame: u64,
    weight: u64,
}

#[derive(Default)]
struct Sums {
    pending: Vec<Pending>,
    names: HashMap<usize, String>,
    /// By kind: dispatches, ticks.
    kinds: HashMap<Kind, (u64, u64)>,
    /// By pipeline: its kind, dispatches, ticks.
    pipelines: HashMap<usize, (Kind, u64, u64)>,
    /// Pairs never written (their list did not run).
    lost: u64,
}

static SUMS: Mutex<Option<Sums>> = Mutex::new(None);

pub(crate) fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_RT_STAMPS").is_some_and(|v| v == "1"))
}

fn ring() -> Option<&'static Ring> {
    RING.get_or_init(|| {
        let host = super::host()?;
        host.make_rt_ring()
            .inspect_err(|e| tracing::warn!(error = %e, "no stamps around dispatches"))
            .ok()
    })
    .as_ref()
}

impl Host {
    fn make_rt_ring(&self) -> windows::core::Result<Ring> {
        // SAFETY: plain object creation; the mapping holds `PAIRS` pairs.
        unsafe {
            let mut heap: Option<ID3D12QueryHeap> = None;
            self.device.CreateQueryHeap(
                &D3D12_QUERY_HEAP_DESC {
                    Type: D3D12_QUERY_HEAP_TYPE_TIMESTAMP,
                    Count: 2 * PAIRS as u32,
                    NodeMask: 0,
                },
                &mut heap,
            )?;
            let heap = heap.ok_or_else(windows::core::Error::empty)?;
            let back = self
                .read_back_buffer(16 * PAIRS as u64)
                .ok_or_else(windows::core::Error::empty)?;
            let mut data = std::ptr::null_mut();
            back.Map(0, None, Some(&mut data))?;
            std::ptr::write_bytes(data.cast::<u8>(), 0, 16 * PAIRS);
            Ok(Ring {
                heap,
                back,
                data: data as usize,
                ticks_per_ms: self.queue.GetTimestampFrequency()? as f64 / 1000.0,
            })
        }
    }
}

/// The first stamp of a draw about to be recorded into `list`
/// (`VICTORY_DRAW_STAMPS=1`); the pair's place, for [`after`] with
/// [`Kind::Draws`].
pub(crate) fn draw_before(list: &ID3D12GraphicsCommandList) -> Option<usize> {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if !*ON.get_or_init(|| std::env::var_os("VICTORY_DRAW_STAMPS").is_some_and(|v| v == "1")) {
        return None;
    }
    start(list)
}

/// A pass's stamps: what a list has open since its last barrier.
struct Region {
    pair: usize,
    /// Recorded for the title's compute queue.
    compute: bool,
    pso: usize,
    name: String,
    /// When it opened: a pass still open in a later frame (its list was
    /// closed by us and recorded again) is not counted.
    frame: u64,
}

/// By list: the pass open in it.
static REGIONS: Mutex<Option<HashMap<usize, Region>>> = Mutex::new(None);

/// Whether the work between the title's barriers is timed
/// (`VICTORY_PASS_STAMPS=1`). Its stamps stand where the card waits anyway,
/// so unlike stamps around every draw they keep the work as it overlaps.
pub(crate) fn passes_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_PASS_STAMPS").is_some_and(|v| v == "1"))
}

/// Before a draw or dispatch of the pipeline `pso` (`name`) into `list`: a
/// pass opens if none is open in it.
pub(crate) fn pass_call(list: &ID3D12GraphicsCommandList, pso: usize, name: &str) {
    if !passes_on() {
        return;
    }
    let key = windows::core::Interface::as_raw(list) as usize;
    let mut regions = REGIONS.lock().unwrap_or_else(|e| e.into_inner());
    let regions = regions.get_or_insert_with(HashMap::new);
    if regions.contains_key(&key) {
        return;
    }
    if let Some(pair) = start(list) {
        regions.insert(
            key,
            Region {
                pair,
                compute: LIST_KIND.get() == 2,
                pso,
                name: name.to_owned(),
                frame: crate::frame::current(),
            },
        );
    }
}

/// At one of the title's barriers in `list`, or its close: the open pass
/// ends.
pub(crate) fn pass_cut(list: &ID3D12GraphicsCommandList) {
    if !passes_on() {
        return;
    }
    let key = windows::core::Interface::as_raw(list) as usize;
    let region = REGIONS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_mut()
        .and_then(|r| r.remove(&key));
    if let Some(r) = region
        && r.frame == crate::frame::current()
    {
        let kind = if r.compute { Kind::ComputePasses } else { Kind::Passes };
        after_weighted(list, Some(r.pair), kind, r.pso, &r.name, 1);
    }
}

/// The first stamp of a dispatch about to be recorded into `list`; the pair's
/// place, for [`after`].
pub(crate) fn before(list: &ID3D12GraphicsCommandList) -> Option<usize> {
    if !on() {
        return None;
    }
    start(list)
}

fn start(list: &ID3D12GraphicsCommandList) -> Option<usize> {
    let ring = ring()?;
    let pair = (NEXT.fetch_add(1, Relaxed) as usize) % PAIRS;
    // SAFETY: an open list; the query is inside the heap.
    unsafe { list.EndQuery(&ring.heap, D3D12_QUERY_TYPE_TIMESTAMP, 2 * pair as u32) };
    Some(pair)
}

pub(crate) struct Scope<'a>(
    Option<(&'a ID3D12GraphicsCommandList, usize, &'static str, u64)>,
    #[allow(dead_code)] Option<super::tiles::Scope>,
);

impl Drop for Scope<'_> {
    fn drop(&mut self) {
        if let Some((list, pair, label, weight)) = self.0 {
            after_weighted(
                list,
                Some(pair),
                Kind::Other,
                label.as_ptr() as usize,
                label,
                weight,
            );
        }
    }
}

pub(crate) fn port<'a>(
    get: impl FnOnce() -> &'a ID3D12GraphicsCommandList,
    label: &'static str,
) -> Option<Scope<'a>> {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let timed =
        *ON.get_or_init(|| std::env::var_os("VICTORY_PORT_TIMES").is_some_and(|v| v == "1"));
    if !timed && !super::tiles::open() {
        return None;
    }
    let list = get();
    let tile = super::tiles::scope(list, label);
    let pair = if timed { start(list) } else { None };
    (pair.is_some() || tile.is_some()).then(|| Scope(pair.map(|pair| (list, pair, label, 1)), tile))
}

pub(crate) fn sample<'a>(
    get: impl FnOnce() -> &'a ID3D12GraphicsCommandList,
    label: &'static str,
) -> Option<Scope<'a>> {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    static SEQ: AtomicU64 = AtomicU64::new(0);
    if !*ON.get_or_init(|| std::env::var_os("VICTORY_PASS_SAMPLE").is_some_and(|v| v == "1")) {
        return None;
    }
    let mut x = SEQ.fetch_add(1, Relaxed);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d049bb133111eb);
    if x >> 59 != 0 {
        return None;
    }
    let list = get();
    start(list).map(|pair| Scope(Some((list, pair, label, 32)), None))
}

/// The second stamp of the dispatch just recorded, and its pair read back.
pub(crate) fn after(
    list: &ID3D12GraphicsCommandList,
    pair: Option<usize>,
    kind: Kind,
    pso: usize,
    name: &str,
) {
    after_weighted(list, pair, kind, pso, name, 1);
}

fn after_weighted(
    list: &ID3D12GraphicsCommandList,
    pair: Option<usize>,
    kind: Kind,
    pso: usize,
    name: &str,
    weight: u64,
) {
    let (Some(pair), Some(ring)) = (pair, RING.get().and_then(Option::as_ref)) else {
        return;
    };
    // SAFETY: an open list; queries and destination inside heap and buffer
    // (a read-back buffer is always a copy's destination).
    unsafe {
        list.EndQuery(&ring.heap, D3D12_QUERY_TYPE_TIMESTAMP, 2 * pair as u32 + 1);
        list.ResolveQueryData(
            &ring.heap,
            D3D12_QUERY_TYPE_TIMESTAMP,
            2 * pair as u32,
            2,
            &ring.back,
            16 * pair as u64,
        );
    }
    let mut sums = SUMS.lock().unwrap_or_else(|e| e.into_inner());
    let sums = sums.get_or_insert_with(Default::default);
    if !sums.names.contains_key(&pso) {
        sums.names.insert(pso, name.to_owned());
    }
    sums.pending.push(Pending {
        pair,
        weight,
        kind,
        pso,
        frame: crate::frame::current(),
    });
    if sums.pending.len() % 4096 == 0 {
        read(ring, sums, crate::frame::current());
    }
}

/// Reads the pairs of frames that have run.
fn read(ring: &Ring, sums: &mut Sums, now: u64) {
    let pending = std::mem::take(&mut sums.pending);
    for p in pending {
        if p.frame + 3 > now {
            sums.pending.push(p);
            continue;
        }
        // SAFETY: inside the mapping; the card writes whole words.
        let (start, end) = unsafe {
            let at = (ring.data as *mut u64).add(2 * p.pair);
            (at.read_volatile(), at.add(1).read_volatile())
        };
        if start == 0 || end == 0 {
            if p.frame + 30 > now {
                sums.pending.push(p);
            } else {
                sums.lost += 1;
            }
            continue;
        }
        // SAFETY: as above.
        unsafe {
            let at = (ring.data as *mut u64).add(2 * p.pair);
            at.write_volatile(0);
            at.add(1).write_volatile(0);
        }
        let took = end.saturating_sub(start).saturating_mul(p.weight);
        let k = sums.kinds.entry(p.kind).or_default();
        *k = (k.0 + p.weight, k.1 + took);
        let e = sums.pipelines.entry(p.pso).or_insert((p.kind, 0, 0));
        *e = (e.0, e.1 + p.weight, e.2 + took);
    }
}

/// For the frame-rate line: the sums since the last one, per frame.
/// `VICTORY_DISPATCH_SIZES=<hash>,<hash>...`: the compute programs whose dispatches are
/// counted (by the start of their container's hash, as the pipelines' names give it).
fn sized_names() -> &'static [String] {
    static NAMES: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    NAMES.get_or_init(|| {
        std::env::var("VICTORY_DISPATCH_SIZES")
            .map(|v| v.split(',').map(|h| h.trim().to_owned()).filter(|h| !h.is_empty()).collect())
            .unwrap_or_default()
    })
}

/// By pipeline name: direct dispatches, their thread groups in all, the most groups of one,
/// indirect dispatches, and the most commands one of those may run.
static SIZES: Mutex<Option<HashMap<String, [u64; 5]>>> = Mutex::new(None);

/// A dispatch of the pipeline `name`: of `groups` thread groups, or indirect with at most
/// `groups` commands (`VICTORY_DISPATCH_SIZES`).
pub(crate) fn sized(name: &str, groups: u64, indirect: bool) {
    let names = sized_names();
    if names.is_empty() || !names.iter().any(|h| name.contains(h.as_str())) {
        return;
    }
    let mut sizes = SIZES.lock().unwrap_or_else(|e| e.into_inner());
    let e = sizes.get_or_insert_with(HashMap::new).entry(name.to_owned()).or_default();
    if indirect {
        e[3] += 1;
        e[4] = e[4].max(groups);
    } else {
        e[0] += 1;
        e[1] += groups;
        e[2] = e[2].max(groups);
    }
}

fn sized_line(frames: f64) {
    let taken = SIZES.lock().unwrap_or_else(|e| e.into_inner()).take();
    for (name, [n, groups, most, indirect, commands]) in taken.into_iter().flatten() {
        tracing::info!(
            "dispatch sizes per frame: {:.1} direct dispatches of {:.0} thread groups each ({:.0} a frame, the largest {most}), {:.1} indirect ones (at most {commands} commands) {name}",
            n as f64 / frames,
            if n == 0 { 0.0 } else { groups as f64 / n as f64 },
            groups as f64 / frames,
            indirect as f64 / frames,
        );
    }
}

pub(crate) fn line(frames: f64) {
    sized_line(frames);
    let Some(ring) = RING.get().and_then(Option::as_ref) else {
        return;
    };
    let mut guard = SUMS.lock().unwrap_or_else(|e| e.into_inner());
    let Some(sums) = guard.as_mut() else {
        return;
    };
    read(ring, sums, crate::frame::current());
    let ms = |ticks: u64| ticks as f64 / ring.ticks_per_ms / frames;
    let mut kinds: Vec<String> = [
        Kind::Builder,
        Kind::Walks,
        Kind::Other,
        Kind::Draws,
        Kind::Passes,
        Kind::ComputePasses,
    ]
    .iter()
    .map(|k| {
        let (n, t) = sums.kinds.get(k).copied().unwrap_or_default();
        format!("{} {:.1} ms in {:.0}", k.name(), ms(t), n as f64 / frames)
    })
    .collect();
    kinds.push(format!(
        "{:.1} pairs not written",
        sums.lost as f64 / frames
    ));
    tracing::info!(
        "renderer port RT: the card's time on dispatches per frame, by their own stamps (VICTORY_RT_STAMPS=1): {}",
        kinds.join(", ")
    );
    let mut top: Vec<(usize, (Kind, u64, u64))> = sums.pipelines.drain().collect();
    top.sort_unstable_by_key(|(_, (_, _, t))| std::cmp::Reverse(*t));
    // `VICTORY_STAMPS_TOP=<n>`: the n pipelines that cost most (20 if unset).
    static TOP: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    let most = *TOP.get_or_init(|| {
        std::env::var("VICTORY_STAMPS_TOP")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(20)
    });
    for (pso, (kind, n, t)) in top.into_iter().take(most) {
        let name = sums.names.get(&pso).map_or("?", String::as_str);
        tracing::info!(
            "renderer port RT: dispatches by their own stamps per frame: {:.2} ms in {:.1} ({}) {name}",
            ms(t),
            n as f64 / frames,
            kind.name()
        );
    }
    sums.kinds.clear();
    sums.lost = 0;
}
