//! Host ray queries in place of listed structure walks
//! (`VICTORY_HOST_RT=1 VICTORY_HOST_RT_SITES=1`).
//!
//! A program that tests rays against the console's ray-tracing structures
//! walks them itself: a loop of node tests (`image_bvh*_intersect_ray`)
//! over title memory. With host ray tracing the host builds structures of
//! its own (`victory-gpu`'s `host_rt`), and a walk the table below lists,
//! a *site*, is replaced by an inline query against the host's top level:
//! its first block E becomes one synthetic instruction ([`Synthetic`]) that
//! the lowering makes a `RayQuery` (`lower/query.rs`), and E jumps to the
//! walk's exit X. The rest of the walk is dropped.
//!
//! Only sites without a candidate body are taken (every candidate an opaque
//! triangle, the walk's outputs only "hit or not"). Before a program is
//! changed, its code is checked against what the table says of it:
//! - E and X are single blocks; the walk W (the blocks reached from E
//!   without passing X) is entered only at E and left only to X;
//! - its one node test is the listed one, naming the listed ray registers;
//! - nothing in W stores, exports or sends;
//! - EXEC at X is EXEC at E;
//! - every read of an output after the walk is a hit test (a compare with
//!   0, or bit 2), which gives the same for the walk's node pointer and the
//!   query's 1 ([`status_test`]);
//! - the substituted program keeps every per-lane resource loop proven.
//!
//! A check that fails leaves the program as it was, with its walks.
//!
//! After larp's `emit/sites.rs` and its table (GPL-3): the path of a site
//! without a candidate body, with its checks but for the lane conditions
//! (larp's check 4 proves that no lane reads an output the walk did not
//! write; here the reads after X are checked to be hit tests, and the
//! listed program is fixed by its hash).

use std::collections::{BTreeSet, HashSet};

use crate::ShaderError;
use crate::gfx10::{Encoding, Fields, Instruction, Operand};
use crate::ir::{Block, EXEC, Exit, Inst, Program, Reg, Value};
use crate::native::NativeProgram;

pub use super::shader::{RTAS_VIEWS, SLOT_RTAS, USER_RTAS};

const FORCE_OPAQUE: u32 = 0x1;
const ACCEPT_FIRST_HIT_AND_END_SEARCH: u32 = 0x4;
const CULL_FRONT_FACING_TRIANGLES: u32 = 0x20;

/// Whether listed walks become host ray queries: `VICTORY_HOST_RT_SITES=1`
/// with `VICTORY_HOST_RT=1` (the host's structures built). Part of the
/// translation of the programs listed: the shader cache keys those on it
/// ([`applies_to`]).
pub fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let one = |name| crate::envs::var_os(name).is_some_and(|v| v == "1");
    FORCED.with(std::cell::Cell::get)
        || *ON.get_or_init(|| one("VICTORY_HOST_RT") && one("VICTORY_HOST_RT_SITES"))
}

/// Whether `container`'s translation is one with host ray queries: the
/// setting is on and the program is listed. Only those programs' cache keys
/// change with the setting, so turning it on translates them alone again.
pub fn applies_to(container: &[u8]) -> bool {
    on() && {
        let name = super::switches::hash_of(container);
        u64::from_str_radix(&name, 16).is_ok_and(|hash| TABLE.iter().any(|e| e.hash == hash))
    }
}

/// The cache key's revision of a program with host ray queries.
pub const REVISION: &str = "victory host ray query sites 1";

thread_local! {
    /// Sites substituted whatever the setting ([`with_sites`]).
    static FORCED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Runs `f` (a translation) with the sites substituted, whatever
/// `VICTORY_HOST_RT` says: for tests and offline tools.
pub fn with_sites<T>(f: impl FnOnce() -> T) -> T {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            FORCED.with(|c| c.set(self.0));
        }
    }
    let _restore = Restore(FORCED.with(|c| c.replace(true)));
    f()
}

/// What an output register holds after X.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Meaning {
    /// The walk's committed node pointer: a triangle's pointer (never 0,
    /// bit 2 clear) after a commit, else the register's value at E. The
    /// query gives 1 on a hit and the value at E on a miss; read only by
    /// hit tests, which give the same for both.
    Hit,
}

/// One walk of a program.
#[derive(Debug)]
pub(crate) struct Site {
    /// The walk's first block (E) and the block it leaves to (X).
    pub entry: usize,
    pub exit: usize,
    /// The walk's one node test (`image_bvh64_intersect_ray`).
    pub test: usize,
    /// The ray as the node test names it: t max, origin x y z, direction
    /// x y z (VGPRs).
    pub ray: [u8; 7],
    /// The `s_load_dwordx4` of the structure view.
    pub view: usize,
    /// The loads of the structure's root pointer outside the walk (made
    /// constants: nothing reads them once the walk is gone).
    pub roots: &'static [usize],
    pub flags: u32,
    pub mask: u32,
    pub tmin: f32,
    pub outputs: &'static [(u8, Meaning)],
}

impl Site {
    /// The registers the query reads besides EXEC: the ray.
    fn inputs(&self) -> Vec<Reg> {
        let mut regs: Vec<Reg> = Vec::new();
        for r in self.ray.map(Reg::V) {
            if !regs.contains(&r) {
                regs.push(r);
            }
        }
        regs
    }
}

struct Entry {
    /// The program's hash (the start of its container's BLAKE3).
    hash: u64,
    sites: &'static [Site],
}

const TABLE: &[Entry] = &[
    // f607780aa8e502d0 (wave32, 64-bit node test). Per thread a shadow ray
    // from a light probe towards the light: a near query, then, where it
    // missed and the far distance is past the near one, a far query against
    // the second structure from the moved origin with what is left of t max.
    // Each walk keeps the committed triangle's node pointer in v7 (0 before
    // the walk) and leaves at the first commit; the code after it reads only
    // whether v7 is 0.
    Entry {
        hash: 0xf607_780a_a8e5_02d0,
        sites: &[
            // Near: structure view at table +0x80 (loaded at 0x5c), the root
            // pointer loaded at 0x384. The loop is entered at 0x438 and left
            // to 0xb38. Instance mask bit 6; no culling; a commit ends the
            // lane's walk; triangles at 0 <= t < t max.
            Site {
                entry: 0x438,
                exit: 0xb38,
                test: 0x688,
                ray: [14, 16, 47, 17, 19, 21, 5],
                view: 0x5c,
                roots: &[0x384],
                flags: FORCE_OPAQUE | ACCEPT_FIRST_HIT_AND_END_SEARCH,
                mask: 0x40,
                tmin: 0.0,
                outputs: &[(7, Meaning::Hit)],
            },
            // Far: structure view at table +0x60 (loaded at 0xb58), the root
            // pointer loaded at 0xbc4. Entered at 0xc30, left to 0x1340.
            // Mask bit 6; the cull multiplier is -1, which with the
            // instances' flags rejects front faces.
            Site {
                entry: 0xc30,
                exit: 0x1340,
                test: 0xe80,
                ray: [46, 14, 15, 9, 17, 18, 13],
                view: 0xb58,
                roots: &[0xbc4],
                flags: FORCE_OPAQUE
                    | ACCEPT_FIRST_HIT_AND_END_SEARCH
                    | CULL_FRONT_FACING_TRIANGLES,
                mask: 0x40,
                tmin: 0.0,
                outputs: &[(7, Meaning::Hit)],
            },
        ],
    },
];

/// Site `n` (its ordinal over the whole table).
pub(crate) fn site(n: u32) -> Option<&'static Site> {
    TABLE.iter().flat_map(|e| e.sites).nth(n as usize)
}

/// Which of its program's structure views site `n` traces (`k` of
/// `t<SLOT_RTAS + k>`): its view's place among the program's distinct ones.
pub(crate) fn view_slot(n: u32) -> Option<u32> {
    let mut first = 0;
    for e in TABLE {
        let len = e.sites.len() as u32;
        if n < first + len {
            let views = program_views(e.sites);
            let view = e.sites[(n - first) as usize].view;
            return views.iter().position(|&v| v == view).map(|k| k as u32);
        }
        first += len;
    }
    None
}

/// The distinct view loads of a program's sites, in table order.
fn program_views(sites: &[Site]) -> Vec<usize> {
    let mut views: Vec<usize> = Vec::new();
    for s in sites {
        if !views.contains(&s.view) {
            views.push(s.view);
        }
    }
    views
}

/// The ordinal of the first site of the program with this hash.
fn first_ordinal(hash: u64) -> u32 {
    TABLE
        .iter()
        .take_while(|e| e.hash != hash)
        .map(|e| e.sites.len() as u32)
        .sum()
}

/// The `v_nop` word and the mark after it: an instruction of ours, never
/// decoded from code.
const VNOP: u32 = 0x7E00_0000;
const MARK: u32 = 0x5254_4851;
/// The one kind of synthetic instruction: the query of a site.
const QUERY: u32 = 0;

/// The query of site `site` (ordinal), at E: writes the outputs in the
/// lanes of EXEC.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Synthetic {
    pub site: u32,
}

impl Synthetic {
    /// The synthetic instruction `inst` is, if it is one.
    pub(crate) fn of(inst: &Instruction) -> Option<Synthetic> {
        let w = &inst.words;
        (w.len() == 4 && w[0] == VNOP && w[1] == MARK && w[2] == QUERY)
            .then(|| Synthetic { site: w[3] })
    }

    fn machine(self, offset: usize) -> Instruction {
        Instruction::new(offset, Encoding::Vop1, 0, vec![VNOP, MARK, QUERY, self.site])
    }

    /// Its operands ([`crate::ir::operand_reads`]): the ray and EXEC.
    pub(crate) fn operand_reads(self, lanes: u8) -> Vec<Reg> {
        let Some(site) = site(self.site) else {
            return Vec::new();
        };
        let mut regs = site.inputs();
        regs.extend((0..lanes).map(|i| Reg::S(EXEC + i)));
        regs
    }

    /// Registers read and written: the outputs are written in the lanes of
    /// EXEC and keep their value in the others, so they are read too.
    fn effects(self, lanes: u8) -> (Vec<Reg>, Vec<Reg>) {
        let Some(site) = site(self.site) else {
            return (Vec::new(), Vec::new());
        };
        let outputs: Vec<Reg> = site.outputs.iter().map(|o| Reg::V(o.0)).collect();
        let mut reads = self.operand_reads(lanes);
        for &o in &outputs {
            if !reads.contains(&o) {
                reads.push(o);
            }
        }
        (reads, outputs)
    }

    fn inst(self, offset: usize, wave64: bool) -> Inst {
        let machine = self.machine(offset);
        let fields = machine.fields(wave64);
        let (reads, writes) = self.effects(1 + u8::from(wave64));
        Inst {
            machine,
            fields,
            reads: reads.into_iter().map(|r| (r, crate::ir::NONE)).collect(),
            writes: writes.into_iter().map(|r| (r, crate::ir::NONE)).collect(),
        }
    }
}

/// What [`plan`] verified: the sites to substitute.
#[derive(Debug)]
pub(crate) struct Plan {
    sites: Vec<(u32, &'static Site)>,
}

/// The sites of the program with this hash, checked against `p` (the
/// program as decoded): `None` when the program is not listed; otherwise
/// the plan, or the first check that failed.
pub(crate) fn plan(hash: u64, p: &Program) -> Option<Result<Plan, String>> {
    let entry = TABLE.iter().find(|e| e.hash == hash)?;
    Some(check_all(entry, p))
}

fn check_all(entry: &Entry, p: &Program) -> Result<Plan, String> {
    if p.wave64 {
        return Err("a wave64 program (the sites are read for wave32)".into());
    }
    if program_views(entry.sites).len() > usize::from(RTAS_VIEWS) {
        return Err(format!(
            "more structure views than the {RTAS_VIEWS} structure slots"
        ));
    }
    let first = first_ordinal(entry.hash);
    let mut walks: Vec<Vec<bool>> = Vec::new();
    for (k, site) in entry.sites.iter().enumerate() {
        let at = |why: String| format!("site {k} (E {:#x}): {why}", site.entry);
        let w = check_site(site, p).map_err(at)?;
        let (e, x) = (
            block_at(p, site.entry).unwrap_or(0),
            block_at(p, site.exit).unwrap_or(0),
        );
        if !exec_kept(p, &w, e, x) {
            return Err(at(
                "EXEC at X: X does not set it and the walk may leave it other than at E".into(),
            ));
        }
        walks.push(w);
    }
    for a in 0..walks.len() {
        for b in a + 1..walks.len() {
            if walks[a].iter().zip(&walks[b]).any(|(x, y)| *x && *y) {
                return Err(format!("sites {a} and {b}: the walks overlap"));
            }
        }
    }
    // (a value of a walk read by another walk is read by that walk's query,
    // which keeps it where it misses, as the walk does)
    let all: Vec<bool> = (0..p.blocks.len())
        .map(|b| walks.iter().any(|w| w[b]))
        .collect();
    for (k, site) in entry.sites.iter().enumerate() {
        outputs_check(site, p, &all)
            .map_err(|why| format!("site {k} (E {:#x}): {why}", site.entry))?;
    }
    Ok(Plan {
        sites: entry
            .sites
            .iter()
            .enumerate()
            .map(|(k, s)| (first + k as u32, s))
            .collect(),
    })
}

/// The walk W of `site` (by block), after checking its shape, its node test
/// and that it has no side effects.
fn check_site(site: &Site, p: &Program) -> Result<Vec<bool>, String> {
    let e = block_at(p, site.entry).ok_or_else(|| "entry: no single block at E".to_string())?;
    let x = block_at(p, site.exit).ok_or_else(|| "exit: no single block at X".to_string())?;
    // W: reachable from E without passing X.
    let mut w = vec![false; p.blocks.len()];
    let mut work = vec![e];
    w[e] = true;
    let mut reaches_x = false;
    while let Some(b) = work.pop() {
        for s in p.blocks[b].exit.successors() {
            if s == x {
                reaches_x = true;
                continue;
            }
            if !w[s] {
                w[s] = true;
                work.push(s);
            }
        }
    }
    if !reaches_x {
        return Err("exit: X is not reached from E".into());
    }
    // One entry, one exit. A block no path from the program's entry
    // reaches has no edges that count.
    let mut reached = vec![false; p.blocks.len()];
    for b in crate::ir::reverse_postorder(&p.blocks) {
        reached[b] = true;
    }
    if !reached[e] {
        return Err("entry: E is not reached from the program's entry".into());
    }
    for (b, block) in p.blocks.iter().enumerate().filter(|(b, _)| w[*b]) {
        if b != e && block.preds.iter().any(|&q| !w[q] && reached[q]) {
            return Err("one entry: an edge from outside enters the walk past E".into());
        }
        if block.exit.successors().iter().any(|&s| !w[s] && s != x) {
            return Err("one exit: an edge leaves the walk elsewhere than to X".into());
        }
    }
    if !p.blocks[e].preds.iter().any(|&q| !w[q] && reached[q]) {
        return Err("entry: E is not entered from outside the walk".into());
    }
    let walk = || {
        p.blocks
            .iter()
            .enumerate()
            .filter(|(b, _)| w[*b])
            .flat_map(|(_, b)| b.insts.iter())
    };
    // The node test: the listed one, alone, in the 64-bit form.
    let tests: Vec<&Inst> = walk()
        .filter(|i| i.name().starts_with("image_bvh"))
        .collect();
    let [test] = tests[..] else {
        return Err("node tests: not exactly one in the walk".into());
    };
    if test.machine.offset != site.test || test.name() != "image_bvh64_intersect_ray" {
        return Err("node tests: not the listed one, as image_bvh64_intersect_ray".into());
    }
    let Fields::Image { addr, .. } = &test.fields else {
        return Err("node tests: not an image instruction".into());
    };
    let regs: Vec<u8> = addr
        .iter()
        .flat_map(regs_of)
        .filter_map(|r| match r {
            Reg::V(v) => Some(v),
            _ => None,
        })
        .collect();
    if regs.len() != 12 || regs[2..9] != site.ray {
        return Err("ray: the node test names other registers than the listed ones".into());
    }
    // No store, atomic or export in the walk; LDS writes are its stack, and
    // the exchange that pops it is the only LDS atomic allowed.
    for inst in walk() {
        let name = inst.name();
        let memory = matches!(
            inst.fields,
            Fields::Smem { .. } | Fields::Flat { .. } | Fields::Buffer { .. } | Fields::Image { .. }
        );
        if matches!(inst.fields, Fields::Exp { .. })
            || memory && (name.contains("store") || name.contains("atomic"))
            || name == "s_sendmsg"
        {
            return Err("side effects: the walk stores, exports or sends".into());
        }
        if let Fields::Ds { gds, .. } = inst.fields {
            let plain = ["ds_read", "ds_write", "ds_swizzle", "ds_permute", "ds_bpermute"]
                .iter()
                .any(|p| name.starts_with(p));
            if gds || !(plain || name == "ds_wrxchg_rtn_b32") {
                return Err(format!("side effects: the walk holds an LDS atomic ({name})"));
            }
        }
    }
    // The listed loads are where the table says.
    if !p
        .blocks
        .iter()
        .flat_map(|b| &b.insts)
        .any(|i| i.machine.offset == site.view && i.name() == "s_load_dwordx4")
    {
        return Err("view: no s_load_dwordx4 at the listed place".into());
    }
    Ok(w)
}

/// Whether EXEC at X is EXEC at E, as the query leaves it: X's first
/// instruction sets EXEC from a register without reading it, or every edge
/// from the walk into X carries EXEC as it was at E. The latter by a
/// must-analysis over W of the registers that hold E's EXEC: a copy carries
/// it, a save of EXEC carries its old value, an AND or OR of two such
/// registers is it again; any other write ends it.
fn exec_kept(p: &Program, w: &[bool], e: usize, x: usize) -> bool {
    let exec = Reg::S(EXEC);
    if let Some(first) = p.blocks[x].insts.first()
        && first.name() == "s_mov_b32"
        && first.write(exec).is_some()
        && first.read(exec).is_none()
    {
        return true;
    }
    let transfer = |held: &mut BTreeSet<Reg>, inst: &Inst| {
        let name = inst.name();
        let before = held.clone();
        let src: Vec<Vec<Reg>> = match &inst.fields {
            Fields::Sop { src, .. } => src.iter().map(regs_of).collect(),
            _ => Vec::new(),
        };
        let single = |k: usize| match src.get(k).map(Vec::as_slice) {
            Some(&[r]) => Some(r),
            _ => None,
        };
        let dst = match &inst.fields {
            Fields::Sop { dst: Some(d), .. } => match regs_of(d)[..] {
                [r] => Some(r),
                _ => None,
            },
            _ => None,
        };
        let carried = match name {
            "s_mov_b32" => single(0).is_some_and(|s| before.contains(&s)),
            "s_and_b32" | "s_or_b32" => {
                single(0).is_some_and(|s| before.contains(&s))
                    && single(1).is_some_and(|s| before.contains(&s))
            }
            _ if name.contains("saveexec") => before.contains(&exec),
            _ => false,
        };
        for (r, _) in &inst.writes {
            held.remove(r);
        }
        if carried && let Some(d) = dst {
            held.insert(d);
        }
    };
    let order = crate::ir::reverse_postorder(&p.blocks);
    // `None`: not reached yet (every register).
    let mut out: Vec<Option<BTreeSet<Reg>>> = vec![None; p.blocks.len()];
    let mut changed = true;
    while changed {
        changed = false;
        for &b in order.iter().filter(|&&b| w[b]) {
            let mut held: Option<BTreeSet<Reg>> = (b == e).then(|| BTreeSet::from([exec]));
            for &q in p.blocks[b].preds.iter().filter(|&&q| w[q]) {
                if let Some(o) = &out[q] {
                    held = Some(match held {
                        None => o.clone(),
                        Some(h) => h.intersection(o).copied().collect(),
                    });
                }
            }
            let Some(mut held) = held else { continue };
            for inst in &p.blocks[b].insts {
                transfer(&mut held, inst);
            }
            if out[b].as_ref() != Some(&held) {
                out[b] = Some(held);
                changed = true;
            }
        }
    }
    p.blocks[x]
        .preds
        .iter()
        .filter(|&&q| w[q])
        .all(|&q| out[q].as_ref().is_some_and(|o| o.contains(&exec)))
}

/// Every read outside the walks (`w`: every site's) of a value an output
/// takes in them is a hit test ([`status_test`]), which gives the same for
/// a walk's node pointer and the query's 1. The value is followed through
/// phis and through writes that keep it in the lanes they leave (a VGPR
/// written in some lanes holds its old value in the others).
fn outputs_check(site: &Site, p: &Program, w: &[bool]) -> Result<(), String> {
    for &(reg, meaning) in site.outputs {
        let Meaning::Hit = meaning;
        let r = Reg::V(reg);
        let mut values: HashSet<Value> = HashSet::new();
        for block in p.blocks.iter().enumerate().filter(|(b, _)| w[*b]).map(|(_, b)| b) {
            values.extend(block.phis.iter().filter(|f| f.reg == r).map(|f| f.value));
            for inst in &block.insts {
                values.extend(inst.write(r));
            }
        }
        let mut grown = true;
        while grown {
            grown = false;
            for (b, block) in p.blocks.iter().enumerate().filter(|(b, _)| !w[*b]) {
                let _ = b;
                for f in &block.phis {
                    if !values.contains(&f.value) && f.args.iter().any(|a| values.contains(a)) {
                        values.insert(f.value);
                        grown = true;
                    }
                }
                for inst in &block.insts {
                    let operands = crate::ir::operand_reads(p, inst);
                    for &(read, v) in &inst.reads {
                        if !values.contains(&v) {
                            continue;
                        }
                        if operands.contains(&read) {
                            if read != r || !status_test(inst, r) {
                                return Err(format!(
                                    "outputs: v{reg} read after the walk by {} at {:#x}, \
                                     not a hit test",
                                    inst.name(),
                                    inst.machine.offset
                                ));
                            }
                        } else if let Some(kept) = inst.write(read)
                            && values.insert(kept)
                        {
                            grown = true;
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

/// Whether `inst` reads `r` only as a hit test reads a node pointer: a
/// compare of it with 0 for equality, or its bit 2 (`r & 4`), which is 0 for
/// a committed pointer (a triangle's) and for the query's 1 alike.
fn status_test(inst: &Inst, r: Reg) -> bool {
    let Reg::V(reg) = r else { return false };
    let Fields::Valu(v) = &inst.fields else {
        return false;
    };
    if v.abs != 0
        || v.neg != 0
        || v.opsel != 0
        || v.clamp
        || v.omod != 0
        || v.sdwa.is_some()
        || v.dpp.is_some()
    {
        return false;
    }
    // (inline constants: code 128 + n is n)
    let constant = match inst.name() {
        "v_cmp_eq_u32" | "v_cmp_ne_u32" | "v_cmpx_eq_u32" | "v_cmpx_ne_u32" | "v_cmp_eq_i32"
        | "v_cmp_ne_i32" | "v_cmpx_eq_i32" | "v_cmpx_ne_i32" => 128,
        "v_and_b32" => 132,
        _ => return false,
    };
    let this = Operand::Vector { reg, dwords: 1 };
    let c = Operand::Const(constant);
    v.src[..] == [c, this] || v.src[..] == [this, c]
}

/// The one block at `offset` (copies of blocks share an offset: then none).
fn block_at(p: &Program, offset: usize) -> Option<usize> {
    let mut at = p
        .blocks
        .iter()
        .enumerate()
        .filter(|(_, b)| b.offset == offset)
        .map(|(i, _)| i);
    let first = at.next()?;
    at.next().is_none().then_some(first)
}

/// The registers of an operand (scalars and VGPRs only).
fn regs_of(op: &Operand) -> Vec<Reg> {
    match *op {
        Operand::Scalar { code, dwords } => (0..dwords).map(|k| Reg::S(code + k)).collect(),
        Operand::Vector { reg, dwords } => (0..dwords).map(|k| Reg::V(reg + k)).collect(),
        _ => Vec::new(),
    }
}

/// `p` with its planned sites substituted: E becomes the query and jumps
/// to X, the root pointer loads become constants, and what no longer runs
/// is dropped.
fn apply(plan: &Plan, p: &Program) -> Result<Program, ShaderError> {
    crate::ir::rebuilt(p, |blocks| edit(plan, blocks, p.wave64, p.vgprs))
}

fn edit(plan: &Plan, blocks: &mut Vec<Block>, wave64: bool, vgprs: u16) -> Result<(), &'static str> {
    let find = |blocks: &[Block], offset: usize| blocks.iter().position(|b| b.offset == offset);
    for &(ordinal, site) in &plan.sites {
        let e = find(blocks, site.entry).ok_or("E")?;
        let x = find(blocks, site.exit).ok_or("X")?;
        let q = Synthetic { site: ordinal };
        blocks[e].insts = vec![q.inst(site.entry, wave64)];
        blocks[e].exit = Exit::Jump(x);
        for &r in site.roots {
            const_load(blocks, r, 1, wave64, vgprs)?;
        }
    }
    drop_unreachable(blocks);
    Ok(())
}

/// The load at `offset` (in every block holding it) replaced by a copy of
/// the inline constant `k` (0..=64) into its destination: `v_mov_b32` or
/// `s_mov_b32`.
fn const_load(
    blocks: &mut [Block],
    offset: usize,
    k: u32,
    wave64: bool,
    vgprs: u16,
) -> Result<(), &'static str> {
    let mut found = false;
    // (inline constants 0 to 64 are codes 128 to 192)
    let src = 128 + k.min(64);
    for block in blocks.iter_mut() {
        for inst in block.insts.iter_mut().filter(|i| i.machine.offset == offset) {
            found = true;
            let machine = match inst.writes.first().map(|w| w.0) {
                // v_mov_b32 v<dst>, src
                Some(Reg::V(dst)) => Instruction::new(
                    offset,
                    Encoding::Vop1,
                    1,
                    vec![0x7E00_0000 | u32::from(dst) << 17 | 1 << 9 | src],
                ),
                // s_mov_b32 s<dst>, src
                Some(Reg::S(dst)) if dst < 106 => Instruction::new(
                    offset,
                    Encoding::Sop1,
                    3,
                    vec![0xBE80_0000 | u32::from(dst) << 16 | 3 << 8 | src],
                ),
                _ => return Err("root load destination"),
            };
            *inst = crate::ir::inst_of(machine, wave64, vgprs)
                .map_err(|_| "root load replacement")?
                .ok_or("root load replacement")?;
        }
    }
    if found { Ok(()) } else { Err("root load") }
}

/// Removes the blocks no longer reached from the entry, keeping the others
/// in order.
fn drop_unreachable(blocks: &mut Vec<Block>) {
    let mut seen = vec![false; blocks.len()];
    let mut work = vec![0];
    seen[0] = true;
    while let Some(b) = work.pop() {
        for s in blocks[b].exit.successors() {
            if !seen[s] {
                seen[s] = true;
                work.push(s);
            }
        }
    }
    let mut new = vec![usize::MAX; blocks.len()];
    let mut n = 0;
    for (b, &s) in seen.iter().enumerate() {
        if s {
            new[b] = n;
            n += 1;
        }
    }
    let old = std::mem::take(blocks);
    for (b, mut block) in old.into_iter().enumerate() {
        if !seen[b] {
            continue;
        }
        block.exit = match block.exit {
            Exit::Jump(t) => Exit::Jump(new[t]),
            Exit::Branch { taken, not_taken } => Exit::Branch {
                taken: new[taken],
                not_taken: new[not_taken],
            },
            other => other,
        };
        blocks.push(block);
    }
}

/// `p`, the program of `container`, with its sites substituted when host
/// ray queries are on, the program is listed and every check passes; the
/// outcome is said once per translation.
pub(crate) fn substituted(
    container: &[u8],
    native: &NativeProgram,
    p: &Program,
) -> Option<Program> {
    if !on() {
        return None;
    }
    let name = super::switches::hash_of(container);
    let hash = u64::from_str_radix(&name, 16).ok()?;
    match plan(hash, p)? {
        Err(why) => {
            note(&name, &format!("translated with its walks: {why}"));
            None
        }
        Ok(plan) => match apply(&plan, p) {
            Ok(q) if !loops_kept(native, p, &q) => {
                note(
                    &name,
                    "translated with its walks: a per-lane resource loop proven on the \
                     program is not proven with the queries",
                );
                None
            }
            Ok(q) => {
                note(&name, &format!("{} walks as host ray queries", plan.sites.len()));
                Some(q)
            }
            Err(e) => {
                note(&name, &format!("translated with its walks: the substitution: {e}"));
                None
            }
        },
    }
}

/// Whether every per-lane resource loop whose compare resource tracking
/// proves on `p` is proven on `q`, `p` with its sites substituted, which is
/// the program the lowering emits.
fn loops_kept(native: &NativeProgram, p: &Program, q: &Program) -> bool {
    let proven = |p: &Program| -> Option<BTreeSet<(usize, usize)>> {
        let st = crate::structure::structure(p).ok()?;
        let res = crate::resource::track(p, &native.layout, native.stage, Some(&st)).ok()?;
        Some(res.waterfall.compares.iter().copied().collect())
    };
    let Some(before) = proven(p) else {
        return true;
    };
    let offsets: BTreeSet<usize> = before
        .iter()
        .map(|&(b, i)| p.blocks[b].insts[i].machine.offset)
        .collect();
    let Some(after) = proven(q) else {
        return offsets.is_empty();
    };
    q.blocks.iter().enumerate().all(|(b, block)| {
        block
            .insts
            .iter()
            .enumerate()
            .all(|(i, inst)| !offsets.contains(&inst.machine.offset) || after.contains(&(b, i)))
    })
}

/// One line about program `name` on standard error.
pub(crate) fn note(name: &str, what: &str) {
    eprintln!("HOST-RT {name}: {what}");
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    /// The listed program as decoded, from its container
    /// (`VICTORY_HOST_RT_CONTAINERS=<dir>`, not in the repository).
    fn listed() -> Option<Program> {
        let dir = crate::envs::var_os("VICTORY_HOST_RT_CONTAINERS")?;
        let c = std::fs::read(std::path::Path::new(&dir).join("f607780aa8e502d0.cdxil")).ok()?;
        let c = crate::dxbc::Container::parse(&c).ok()?;
        let dxil = c.part(crate::dxbc::FourCC::DXIL).or(c.part(crate::dxbc::FourCC::ACCC))?;
        let native = crate::native_programs(dxil.data)
            .ok()?
            .into_iter()
            .find(|p| p.stage == crate::native::HwStage::Cs)?;
        crate::spill::build(&native).ok()
    }

    /// The table's entry with its first site changed by `f`.
    fn changed(f: impl FnOnce(&mut Site)) -> Entry {
        let s = &TABLE[0].sites[0];
        let mut site = Site {
            entry: s.entry,
            exit: s.exit,
            test: s.test,
            ray: s.ray,
            view: s.view,
            roots: s.roots,
            flags: s.flags,
            mask: s.mask,
            tmin: s.tmin,
            outputs: s.outputs,
        };
        f(&mut site);
        let sites: &'static [Site] = Box::leak(Box::new([site]));
        Entry {
            hash: TABLE[0].hash,
            sites,
        }
    }

    /// The checks pass on the program as listed, and refuse it where the
    /// table says something else of it.
    #[test]
    #[ignore = "needs the title's containers: VICTORY_HOST_RT_CONTAINERS=<dir>"]
    fn a_table_that_does_not_match_the_code_is_refused() {
        let Some(p) = listed() else {
            eprintln!("no container: skipped");
            return;
        };
        assert!(check_all(&TABLE[0], &p).is_ok());
        let refused = |f: fn(&mut Site), what: &str| {
            let why = check_all(&changed(f), &p).expect_err(what);
            assert!(why.contains(what), "{why}");
        };
        refused(|s| s.ray.swap(1, 4), "ray");
        refused(|s| s.test += 8, "node tests");
        refused(|s| s.exit = 0xb28, "exit");
        refused(|s| s.view += 4, "view");
        // (the far walk's own E, taken as the near walk's: its X is another)
        refused(|s| s.entry = 0xc30, "exit");
    }
}
