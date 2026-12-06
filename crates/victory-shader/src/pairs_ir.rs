//! A console wave64 program as a wave32 one, two console lanes a thread: thread t holds
//! console lanes t (the first copy) and t + 32 (the second). On a host of 32-lane waves
//! one host wave is then one console wave, with no exchange between host waves.
//!
//! The pass works on registers, before they get their SSA values ([`super::rename`]):
//! - a vector instruction is there twice; the second copy's VGPRs are `vgprs` further on,
//!   and where the first uses the low half of a lane mask it uses the high half;
//! - a 64-bit scalar operation on a mask (or any pair) is its two 32-bit halves, with SCC
//!   set from both;
//! - a branch on EXEC or VCC asks both halves, through SCC.
//!
//! The second copy runs under EXEC_HI. The rest of the translator knows one EXEC, so after
//! the renaming that register is called EXEC in the instructions of the second copy
//! ([`relabel`]): their values are the high half's.
//!
//! - an operation across lanes asks each half and puts the answers together (`across`).
//! - an image operation is each lane's own, as a buffer's: there twice.
//! - a lane shuffle the ISA keeps inside a half of the wave (DPP rows and DPP8, `ds_swizzle`)
//!   is there twice: thread t's two lanes sit at the same place in their halves, so each copy
//!   shuffles its own half; the rows a DPP writes are the second copy's rows 2 and 3.
//!
//! What it cannot do exactly it refuses. Not done here: the thread ids of the second copy
//! (program inputs, the lowering's).

use super::{Block, EXEC, Exit, Inst, NONE, Program, Reg, VCC, effects, liveness, members, reverse_postorder};
use crate::ShaderError;
use crate::gfx10::{self, Encoding, Fields, Instruction, NULL, Operand, Valu};

/// Where the instructions of the second copy are: block and place in it.
pub(super) type Second = Vec<(usize, usize)>;

/// Tests only (`PAIRS_LAX=1`): what is refused is named and left as it is, to see all of it.
fn lax(i: &Inst) -> bool {
    let on = cfg!(test) && std::env::var_os("PAIRS_LAX").is_some();
    if on {
        eprintln!("LAX {:#x} {}", i.machine.offset, i.name());
    }
    on
}

fn refuse(inst: &Inst) -> ShaderError {
    ShaderError::Unsupported {
        offset: inst.machine.offset,
        what: inst.machine.name().unwrap_or("unknown opcode"),
    }
}

/// The 64-bit scalar operations made of two 32-bit ones, bit by bit.
const BITWISE: [&str; 11] = [
    "s_and_b64", "s_or_b64", "s_xor_b64", "s_andn2_b64", "s_orn2_b64", "s_nand_b64", "s_nor_b64",
    "s_xnor_b64", "s_not_b64", "s_mov_b64",
    // Whole quads: four lanes that are neighbours in one half (32 is a multiple of 4).
    "s_wqm_b64",
];

/// The 64-bit scalar operations that choose by SCC and leave it as it is: two 32-bit ones.
const CHOSEN: [&str; 1] = ["s_cselect_b64"];

/// Operand `op` of a 64-bit scalar operation, as its low or high 32 bits.
fn half(op: &Operand, high: bool) -> Option<Operand> {
    Some(match *op {
        Operand::Scalar { code: NULL, .. } => Operand::Scalar { code: NULL, dwords: 1 },
        Operand::Scalar { code, .. } => Operand::Scalar { code: code + u8::from(high), dwords: 1 },
        // 0 to 64: the high half is 0. -1 to -16: it is -1.
        Operand::Const(c @ 128..=192) => Operand::Const(if high { 128 } else { c }),
        Operand::Const(c @ 193..=208) => Operand::Const(if high { 193 } else { c }),
        _ => return None,
    })
}

fn scalar(code: u8) -> Operand {
    Operand::Scalar { code, dwords: 1 }
}

fn inst(like: &Instruction, encoding: Encoding, name: &'static str, dst: Operand, src: Vec<Operand>) -> Option<Inst> {
    let opcode = gfx10::opcode(encoding, name)?;
    let machine = Instruction::new(like.offset, encoding, opcode, like.words.clone());
    let fields = Fields::Sop { dst: Some(dst), src, imm: None };
    made(machine, fields).ok()
}

/// An instruction with its register effects as a wave32 program has them.
fn made(machine: Instruction, fields: Fields) -> Result<Inst, ShaderError> {
    let name = machine.name().unwrap_or("");
    let offset = machine.offset;
    let Some((mut reads, writes)) = effects(&machine, &fields, name, 1, 256)? else {
        return Err(ShaderError::Unsupported { offset, what: "an instruction without effects" });
    };
    for w in writes.iter().filter(|w| matches!(w, Reg::V(_))) {
        if !reads.contains(w) {
            reads.push(*w);
        }
    }
    let unset = |regs: Vec<Reg>| regs.into_iter().map(|r| (r, NONE)).collect();
    Ok(Inst { machine, fields, reads: unset(reads), writes: unset(writes) })
}

fn valu(like: &Instruction, encoding: Encoding, name: &'static str, dst: Operand, src: Vec<Operand>) -> Option<Inst> {
    let opcode = gfx10::opcode(encoding, name)?;
    let machine = Instruction::new(like.offset, encoding, opcode, like.words.clone());
    made(machine, Fields::Valu(Valu { dst: Some(dst), src, ..Default::default() })).ok()
}

/// EXEC in `i` becomes EXEC_HI: the second copy's.
fn under_high(i: &mut Inst) {
    for r in i.reads.iter_mut().chain(&mut i.writes) {
        if r.0 == Reg::S(EXEC) {
            r.0 = Reg::S(EXEC + 1);
        }
    }
}

/// SCC = whether `lo` or `hi` has a bit set. (Written to `to`, which nothing reads: an
/// operation without a result is no lane-mask operation to `structure`.)
fn either(like: &Instruction, to: u8, lo: u8, hi: u8) -> Option<Inst> {
    inst(like, Encoding::Sop2, "s_or_b32", scalar(to), vec![scalar(lo), scalar(hi)])
}

/// The second copy of vector operand `op`; `mask`: a lane mask, its high half.
fn second(op: &mut Operand, vgprs: u16, mask: bool) -> Option<()> {
    match op {
        Operand::Vector { reg, dwords } => {
            let to = u16::from(*reg) + vgprs;
            if u16::from(*reg) + u16::from(*dwords) > vgprs || to + u16::from(*dwords) > 256 {
                return None;
            }
            *reg = to as u8;
        }
        // EXEC named as an operand would be taken for the one the copy runs under (`relabel`).
        Operand::Scalar { code, dwords } if *code <= EXEC + 1 && *code + *dwords > EXEC => return None,
        Operand::Scalar { code, .. } if mask && *code != NULL => *code += 1,
        // vccz, execz, scc, lds_direct
        Operand::Const(251..=254) => return None,
        _ => {}
    }
    Some(())
}

/// `fields` (decoded as wave32) for the second copy; `wide` is the same instruction decoded
/// as wave64: an operand of one dword here and two there is a lane mask.
fn second_fields(fields: &mut Fields, wide: &Fields, vgprs: u16) -> Option<()> {
    let is_mask = |n: &Operand, w: &Operand| {
        matches!((n, w), (Operand::Scalar { dwords: 1, .. }, Operand::Scalar { dwords: 2, .. }))
    };
    match (fields, wide) {
        (Fields::Valu(v), Fields::Valu(w)) => {
            // The second copy's lanes are rows 2 and 3 of the console wave.
            if let Some(gfx10::Dpp::Row { row_mask, .. }) = &mut v.dpp {
                *row_mask = *row_mask >> 2 | 0xC;
            }
            for (n, w) in v.src.iter_mut().zip(&w.src) {
                let m = is_mask(n, w);
                second(n, vgprs, m)?;
            }
            for (n, w) in [(&mut v.dst, &w.dst), (&mut v.carry, &w.carry)] {
                // (a compare into EXEC writes the EXEC the copy runs under)
                if matches!(n, Some(Operand::Scalar { code: EXEC, .. })) {
                    continue;
                }
                if let (Some(n), Some(w)) = (n, w) {
                    let m = is_mask(n, w);
                    second(n, vgprs, m)?;
                }
            }
        }
        (Fields::Ds { dst, addr, data, .. }, _) => {
            for op in dst.iter_mut().chain(addr).chain(data) {
                second(op, vgprs, false)?;
            }
        }
        (Fields::Buffer { data, addr, .. }, _) => {
            for op in data.iter_mut().chain([addr]) {
                second(op, vgprs, false)?;
            }
        }
        (Fields::Image { data, addr, .. }, _) => {
            for op in std::iter::once(data).chain(addr) {
                second(op, vgprs, false)?;
            }
        }
        _ => return None,
    }
    Some(())
}

/// Operations across the console wave's lanes: `out` gets what they are made of, and the
/// places in it of those under EXEC_HI are returned. `t`: four scalars the program does not
/// use, `keep` a fifth. `scc`: SCC is still wanted after `i`; where the parts use SCC for
/// their own questions it is kept in `keep` (1 or 0) and asked back after them. `None`:
/// refused.
///
/// - `v_readfirstlane`: each half's first lane in EXEC; the low half's if it has one, else
///   the high half's if it has one, else lane 0, as the console reads with EXEC empty.
/// - `v_readlane` of a constant lane: lanes 32 to 63 are the second copy's. Of a lane in a
///   scalar: both copies' lane (the scalar's low five bits), and the second's with bit 5 set.
/// - `v_mbcnt_lo/hi`: the first copy's lanes lie below 32 and the second's above, where all
///   of the low half is below them.
/// - `s_bcnt1_i32_b64`: both halves' counts.
/// - `s_ff1_i32_b64`: the low half's first bit if it has one, else the high half's and 32,
///   else -1, as the console's.
fn across(i: &Inst, vgprs: u16, t: [u8; 4], keep: u8, scc: bool, out: &mut Vec<Inst>) -> Option<Vec<usize>> {
    let m = &i.machine;
    let plain = |v: &Valu| {
        (v.neg, v.abs, v.neg_hi, v.opsel, v.opsel_hi, v.omod, v.clamp) == (0, 0, 0, 0, 0, 0, false)
            && v.sdwa.is_none()
            && v.dpp.is_none()
            && v.carry.is_none()
    };
    let [t0, t1, t2, _] = t.map(scalar);
    // SCC into `keep` before parts that use it, and back out of it after them.
    let save = |out: &mut Vec<Inst>| -> Option<()> {
        if scc {
            out.push(inst(m, Encoding::Sop2, "s_cselect_b32", scalar(keep), vec![Operand::Const(129), Operand::Const(128)])?);
        }
        Some(())
    };
    let restore = |out: &mut Vec<Inst>| -> Option<()> {
        if scc {
            let opcode = gfx10::opcode(Encoding::Sopc, "s_cmp_lg_u32")?;
            let machine = Instruction::new(m.offset, Encoding::Sopc, opcode, m.words.clone());
            out.push(made(machine, Fields::Sop { dst: None, src: vec![scalar(keep), Operand::Const(128)], imm: None }).ok()?);
        }
        Some(())
    };
    let moved = |op: &Operand| {
        let mut op = op.clone();
        second(&mut op, vgprs, false).map(|()| op)
    };
    match (i.name(), &i.fields) {
        ("v_readfirstlane_b32", Fields::Valu(v)) if plain(v) => {
            let (dst, src) = (v.dst.clone()?, v.src.first()?);
            if !matches!(src, Operand::Vector { .. }) || !matches!(dst, Operand::Scalar { .. }) {
                return None;
            }
            save(out)?;
            out.push(valu(m, Encoding::Vop1, "v_readfirstlane_b32", t0.clone(), vec![src.clone()])?);
            let mut high = valu(m, Encoding::Vop1, "v_readfirstlane_b32", t1.clone(), vec![moved(src)?])?;
            under_high(&mut high);
            let at = out.len();
            out.push(high);
            let pick = |dst: &Operand, yes: &Operand, no: &Operand| {
                inst(m, Encoding::Sop2, "s_cselect_b32", dst.clone(), vec![yes.clone(), no.clone()])
            };
            out.push(either(m, t[3], EXEC + 1, EXEC + 1)?);
            out.push(pick(&t2, &t1, &t0)?);
            out.push(either(m, t[3], EXEC, EXEC)?);
            out.push(pick(&dst, &t0, &t2)?);
            restore(out)?;
            Some(vec![at])
        }
        ("v_readlane_b32", Fields::Valu(v)) if plain(v) && matches!(&v.src[..], [Operand::Vector { .. }, Operand::Scalar { dwords: 1, .. }]) => {
            let [src, lane @ Operand::Scalar { code, .. }] = &v.src[..] else { return None };
            let dst = v.dst.clone()?;
            if !matches!(dst, Operand::Scalar { dwords: 1, .. }) || *code >= EXEC {
                return None;
            }
            save(out)?;
            // (159 and 160 are the constants 31 and 32)
            out.push(inst(m, Encoding::Sop2, "s_and_b32", t2.clone(), vec![lane.clone(), Operand::Const(159)])?);
            for (to, from) in [(&t0, src.clone()), (&t1, moved(src)?)] {
                let fields = Fields::Valu(Valu { dst: Some(to.clone()), src: vec![from, t2.clone()], ..v.clone() });
                out.push(made(m.clone(), fields).ok()?);
            }
            out.push(inst(m, Encoding::Sop2, "s_and_b32", scalar(t[3]), vec![lane.clone(), Operand::Const(160)])?);
            out.push(inst(m, Encoding::Sop2, "s_cselect_b32", dst, vec![t1, t0])?);
            restore(out)?;
            Some(vec![])
        }
        ("v_readlane_b32", Fields::Valu(v)) if plain(v) => {
            let [src @ Operand::Vector { .. }, Operand::Const(lane @ 128..=191)] = &v.src[..] else {
                return None;
            };
            let (src, lane) = match lane - 128 {
                k @ 0..=31 => (src.clone(), k),
                k => (moved(src)?, k - 32),
            };
            let mut n = i.clone();
            n.fields = Fields::Valu(Valu { src: vec![src, Operand::Const(128 + lane)], ..v.clone() });
            out.push(made(n.machine, n.fields).ok()?);
            Some(vec![])
        }
        ("v_mbcnt_lo_u32_b32" | "v_mbcnt_hi_u32_b32", Fields::Valu(v)) if plain(v) => {
            let [mask @ (Operand::Scalar { .. } | Operand::Const(128..=208)), add] = &v.src[..] else {
                return None;
            };
            let dst = v.dst.as_ref()?;
            let (dst2, add2) = (moved(dst)?, moved(add)?);
            // EXEC named as the mask is not the EXEC the second copy runs under: by way of t0.
            let mask2 = match mask {
                Operand::Scalar { code, .. } if *code == EXEC || *code == EXEC + 1 => {
                    out.push(inst(m, Encoding::Sop1, "s_mov_b32", t0.clone(), vec![mask.clone()])?);
                    t0
                }
                _ => mask.clone(),
            };
            let below = "v_mbcnt_lo_u32_b32";
            let (first, mut high) = if i.name() == below {
                (
                    valu(m, Encoding::Vop3, below, dst.clone(), vec![mask.clone(), add.clone()])?,
                    valu(m, Encoding::Vop3, "v_bcnt_u32_b32", dst2, vec![mask2, add2])?,
                )
            } else {
                (
                    valu(m, Encoding::Vop1, "v_mov_b32", dst.clone(), vec![add.clone()])?,
                    valu(m, Encoding::Vop3, below, dst2, vec![mask2, add2])?,
                )
            };
            under_high(&mut high);
            out.push(first);
            out.push(high);
            Some(vec![out.len() - 1])
        }
        ("s_bcnt1_i32_b64", Fields::Sop { dst: Some(dst), src, .. }) => {
            let src = src.first()?;
            let count = |dst: &Operand, high| {
                inst(m, Encoding::Sop1, "s_bcnt1_i32_b32", dst.clone(), vec![half(src, high)?])
            };
            out.push(count(&t0, false)?);
            out.push(count(&t1, true)?);
            out.push(inst(m, Encoding::Sop2, "s_add_i32", dst.clone(), vec![t0, t1])?);
            // SCC: the count is not 0
            let opcode = gfx10::opcode(Encoding::Sopc, "s_cmp_lg_u32")?;
            let machine = Instruction::new(m.offset, Encoding::Sopc, opcode, m.words.clone());
            let fields = Fields::Sop { dst: None, src: vec![dst.clone(), Operand::Const(128)], imm: None };
            out.push(made(machine, fields).ok()?);
            Some(vec![])
        }
        // (SCC, which the console leaves alone, holds the questions here.)
        ("s_ff1_i32_b64", Fields::Sop { dst: Some(dst), src, .. }) => {
            let src = src.first()?;
            if !matches!(dst, Operand::Scalar { dwords: 1, .. }) {
                return None;
            }
            let (lo, hi) = (half(src, false)?, half(src, true)?);
            let first = |dst: &Operand, of: &Operand| {
                inst(m, Encoding::Sop1, "s_ff1_i32_b32", dst.clone(), vec![of.clone()])
            };
            let any = |of: &Operand| {
                let opcode = gfx10::opcode(Encoding::Sopc, "s_cmp_lg_u32")?;
                let machine = Instruction::new(m.offset, Encoding::Sopc, opcode, m.words.clone());
                made(machine, Fields::Sop { dst: None, src: vec![of.clone(), Operand::Const(128)], imm: None }).ok()
            };
            let pick = |dst: &Operand, yes: &Operand, no: &Operand| {
                inst(m, Encoding::Sop2, "s_cselect_b32", dst.clone(), vec![yes.clone(), no.clone()])
            };
            // The halves are read into temporaries first: the result may be one of them.
            let t3 = scalar(t[3]);
            save(out)?;
            out.push(inst(m, Encoding::Sop1, "s_mov_b32", t0.clone(), vec![lo])?);
            out.push(inst(m, Encoding::Sop1, "s_mov_b32", t1.clone(), vec![hi])?);
            // t2: the high half's first bit and 32 (160 is the constant 32), or -1 (193)
            out.push(first(&t2, &t1)?);
            out.push(inst(m, Encoding::Sop2, "s_add_i32", t2.clone(), vec![t2.clone(), Operand::Const(160)])?);
            out.push(any(&t1)?);
            out.push(pick(&t2, &t2, &Operand::Const(193))?);
            out.push(first(&t3, &t0)?);
            out.push(any(&t0)?);
            out.push(pick(dst, &t3, &t2)?);
            restore(out)?;
            Some(vec![])
        }
        _ => None,
    }
}

/// Whether the vector instruction can be there once for each copy with nothing between them.
fn twice(i: &Inst) -> bool {
    let name = i.name();
    match &i.fields {
        Fields::Valu(v) => {
            // (DPP reads src0 from another lane of the row, or of the group of eight.)
            // (`v_permlane16` and `v_permlanex16` pick lanes of this row or of the other row
            // of the same half.)
            (v.dpp.is_none() || matches!(v.src.first(), Some(Operand::Vector { .. })))
                && (!name.contains("lane") || matches!(name, "v_permlane16_b32" | "v_permlanex16_b32"))
                // (`v_perm_b32` moves bytes inside a lane.)
                && (matches!(name, "v_perm_b32" | "v_permlane16_b32" | "v_permlanex16_b32")
                    || !["v_mbcnt", "v_movrel", "v_swaprel", "v_perm", "v_interp"].iter().any(|n| name.starts_with(n)))
        }
        // (An atomic is each lane's own, the first copy's lanes before the second's.)
        Fields::Ds { gds: false, .. } => {
            // (`ds_swizzle` shuffles inside each 32 lanes: each copy's own.)
            !["ds_append", "ds_consume", "ds_nop", "ds_ordered", "ds_gws"].iter().any(|n| name.starts_with(n))
                && !name.contains("permute")
        }
        // (An atomic is each lane's own here too: every lane in EXEC adds, or takes, by itself.)
        Fields::Buffer { lds: false, tfe: false, .. } => true,
        // A load, a store or a sample with its level given (or level 0): the lane's own
        // address and data, with no derivative taken from its neighbours.
        Fields::Image { tfe: false, .. } => {
            ["image_load", "image_store", "image_get_resinfo"].iter().any(|n| name.starts_with(n))
                || ((name.starts_with("image_sample") || name.starts_with("image_gather4"))
                    && (name.ends_with("_lz") || name.ends_with("_l") || name.contains("_lz_") || name.contains("_l_")))
        }
        _ => false,
    }
}

/// Splits the blocks of a wave64 program (see the module); `vgprs` is its VGPR count.
pub(super) fn split(blocks: &mut [Block], vgprs: u16) -> Result<Second, ShaderError> {
    if 2 * vgprs > 256 {
        return Err(ShaderError::Unsupported { offset: 0, what: "two copies of more than 128 VGPRs" });
    }
    let order = reverse_postorder(blocks);
    let (_, live_out) = liveness(blocks, &order);
    // Scalars the program does not name, for `across`.
    let mut used = [false; 256];
    for (reg, _) in blocks.iter().flat_map(|b| &b.insts).flat_map(|i| i.reads.iter().chain(&i.writes)) {
        if let Reg::S(c) = reg {
            used[usize::from(*c)] = true;
        }
    }
    let mut free = (108..=123u8).chain(super::PARKED..=254).filter(|&c| !used[usize::from(c)]);
    let (Some(a), Some(b), Some(c), Some(d), Some(keep)) = (free.next(), free.next(), free.next(), free.next(), free.next()) else {
        return Err(ShaderError::Unsupported { offset: 0, what: "no free scalars for two copies" });
    };
    let spare = [a, b, c, d];
    let mut at = Second::new();
    for (b, block) in blocks.iter_mut().enumerate() {
        // Whether SCC is wanted after each instruction.
        let mut wanted = members(&live_out[b]).any(|r| r == Reg::Scc);
        let mut scc_after = vec![false; block.insts.len()];
        for (n, i) in block.insts.iter().enumerate().rev() {
            scc_after[n] = wanted;
            if i.writes.iter().any(|w| w.0 == Reg::Scc) {
                wanted = false;
            }
            if i.reads.iter().any(|r| r.0 == Reg::Scc) {
                wanted = true;
            }
        }
        let mut out: Vec<Inst> = Vec::with_capacity(2 * block.insts.len());
        for (n, i) in std::mem::take(&mut block.insts).into_iter().enumerate() {
            let no = refuse(&i);
            let name = i.name();
            let scc_live = scc_after[n];
            let start = out.len();
            if let Some(high) = across(&i, vgprs, spare, keep, scc_live, &mut out) {
                at.extend(high.into_iter().map(|n| (b, n)));
                continue;
            }
            out.truncate(start);
            match &i.fields {
                Fields::Sop { dst, src, .. } if name.ends_with("_b64") => {
                    let narrow = format!("{}_b32", name.trim_end_matches("_b64"));
                    // (`s_andn2_wrexec` and its like write EXEC too, by themselves as a saveexec does)
                    let save = name.ends_with("_saveexec_b64") || name.ends_with("_wrexec_b64");
                    let chosen = CHOSEN.contains(&name);
                    if !save && !chosen && !BITWISE.contains(&name) {
                        if lax(&i) {
                            out.push(i);
                            continue;
                        }
                        return Err(no);
                    }
                    let encoding = i.machine.encoding;
                    let op = gfx10::opcode(encoding, &narrow).ok_or_else(|| refuse(&i))?;
                    let dst = dst.as_ref().ok_or_else(|| refuse(&i))?;
                    for high in [false, true] {
                        let h = |o: &Operand| half(o, high).ok_or_else(|| refuse(&i));
                        let fields = Fields::Sop {
                            dst: Some(h(dst)?),
                            src: src.iter().map(h).collect::<Result<_, _>>()?,
                            imm: None,
                        };
                        let machine = Instruction::new(i.machine.offset, encoding, op, i.machine.words.clone());
                        let mut n = made(machine, fields)?;
                        // (a saveexec names EXEC by itself: the high half's is EXEC_HI)
                        if save && high {
                            under_high(&mut n);
                            at.push((b, out.len()));
                        }
                        out.push(n);
                    }
                    if name != "s_mov_b64" && !chosen {
                        let (lo, hi) = match *dst {
                            _ if save => (EXEC, EXEC + 1),
                            Operand::Scalar { code, .. } if code != NULL => (code, code + 1),
                            _ => return Err(no),
                        };
                        out.push(either(&i.machine, spare[3], lo, hi).ok_or(no)?);
                    }
                }
                Fields::Sopp { .. } if name.starts_with("s_cbranch_exec") || name.starts_with("s_cbranch_vcc") => {
                    // SCC is the question's here: it must not be one the code still wants, unless it
                    // already holds the same answer: the instruction before set it to "EXEC is not
                    // empty" from both halves (a saveexec, or an EXEC write, split above), as the
                    // console's saveexec leaves it, and the question asks that again.
                    let same_answer = name.contains("exec")
                        && out.last().is_some_and(|p| {
                            p.name() == "s_or_b32" && p.read(Reg::S(EXEC)).is_some() && p.read(Reg::S(EXEC + 1)).is_some()
                        });
                    if (scc_live && !same_answer) || !matches!(block.exit, Exit::Branch { .. }) {
                        if lax(&i) {
                            out.push(i);
                            continue;
                        }
                        return Err(no);
                    }
                    if name.contains("exec") {
                        out.push(either(&i.machine, spare[3], EXEC, EXEC + 1).ok_or_else(|| refuse(&i))?);
                    } else {
                        // (of the lanes in EXEC, as `structure` reads VCC where it branches)
                        for (n, t) in [(0, spare[0]), (1, spare[1])] {
                            let and = inst(&i.machine, Encoding::Sop2, "s_and_b32", scalar(t), vec![scalar(VCC + n), scalar(EXEC + n)]);
                            out.push(and.ok_or_else(|| refuse(&i))?);
                        }
                        out.push(either(&i.machine, spare[3], spare[0], spare[1]).ok_or_else(|| refuse(&i))?);
                    }
                    // s_cbranch_scc0 (4) and s_cbranch_scc1 (5)
                    let op = if name.ends_with("nz") { 5 } else { 4 };
                    let machine = Instruction::new(i.machine.offset, Encoding::Sopp, op, i.machine.words.clone());
                    out.push(made(machine, i.fields.clone())?);
                }
                Fields::Sop { .. } | Fields::Sopp { .. } | Fields::Smem { .. } => {
                    // Once, as it is: a scalar operation of no 64-bit mask.
                    if name.contains("b64") || name.contains("wrexec") || name.contains("saveexec") {
                        if lax(&i) {
                            out.push(i);
                            continue;
                        }
                        return Err(no);
                    }
                    out.push(i);
                }
                _ if twice(&i) => {
                    let (mut narrow, wide) = (i.machine.fields(false), i.machine.fields(true));
                    let mut high = narrow.clone();
                    second_fields(&mut high, &wide, vgprs).ok_or(no)?;
                    // The first copy's lanes are rows 0 and 1.
                    if let Fields::Valu(Valu { dpp: Some(gfx10::Dpp::Row { row_mask, .. }), .. }) = &mut narrow {
                        *row_mask |= 0xC;
                    }
                    out.push(made(i.machine.clone(), narrow)?);
                    let mut n = made(i.machine, high)?;
                    under_high(&mut n);
                    at.push((b, out.len()));
                    out.push(n);
                }
                _ => {
                    if lax(&i) {
                        out.push(i);
                        continue;
                    }
                    return Err(no);
                }
            }
        }
        if b == 0 {
            // Every lane of a console wave is in EXEC at the start (its groups are whole waves):
            // EXEC_HI is the entry's too.
            let like = out.first().map(|i| i.machine.clone());
            if let Some(like) = like {
                let start = inst(&like, Encoding::Sop1, "s_mov_b32", scalar(EXEC + 1), vec![scalar(EXEC)]);
                let start = start.ok_or(ShaderError::Unsupported { offset: 0, what: "the entry's EXEC_HI" })?;
                out.insert(0, start);
                at.iter_mut().filter(|p| p.0 == 0).for_each(|p| p.1 += 1);
            }
        }
        block.insts = out;
    }
    Ok(at)
}

/// Calls EXEC_HI by the name EXEC in the instructions of the second copy.
pub(super) fn relabel(p: &mut Program, second: &Second) {
    for &(b, i) in second {
        let inst = &mut p.blocks[b].insts[i];
        for r in inst.reads.iter_mut().chain(&mut inst.writes) {
            if r.0 == Reg::S(EXEC + 1) {
                r.0 = Reg::S(EXEC);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const S_ENDPGM: u32 = 0xBF81_0000;

    fn split_words(words: &[u32]) -> Result<Program, ShaderError> {
        let code: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        crate::ir::build_pairs(&code, 8)
    }

    fn names(p: &Program, b: usize) -> Vec<&'static str> {
        p.blocks[b].insts.iter().map(|i| i.name()).collect()
    }

    /// v_cmp_gt_u32 vcc, 5, v0; s_and_saveexec_b64 s[2:3], vcc; s_cbranch_execz +1;
    /// v_mov_b32 v1, 7; s_endpgm
    const GUARDED: [u32; 5] = [0x7D88_0085, 0xBE82_246A, 0xBF88_0001, 0x7E02_0287, S_ENDPGM];

    #[test]
    fn a_guarded_move_is_there_twice_under_its_own_half_of_exec() {
        let p = split_words(&GUARDED).unwrap();
        assert!(!p.wave64);
        assert_eq!(
            names(&p, 0),
            [
                "s_mov_b32", "v_cmp_gt_u32", "v_cmp_gt_u32", "s_and_saveexec_b32", "s_and_saveexec_b32", "s_or_b32", "s_or_b32",
                "s_cbranch_scc0",
            ]
        );
        assert_eq!(names(&p, 1), ["v_mov_b32", "v_mov_b32"]);
        let [first, second] = &p.blocks[1].insts[..] else { panic!() };
        // v1, and v1 of the second copy
        assert!(first.write(Reg::V(1)).is_some() && second.write(Reg::V(9)).is_some());
        // each under what its half of the saveexec left in EXEC
        let exec = |i: &Inst| i.read(Reg::S(EXEC)).unwrap();
        assert_ne!(exec(first), exec(second));
        assert_eq!(exec(first), p.blocks[0].insts[3].write(Reg::S(EXEC)).unwrap());
        assert_eq!(exec(second), p.blocks[0].insts[4].write(Reg::S(EXEC)).unwrap());
        // the compares ask v0 and the second copy's v0
        assert!(p.blocks[0].insts[1].read(Reg::V(0)).is_some());
        assert!(p.blocks[0].insts[2].read(Reg::V(8)).is_some());
    }

    #[test]
    fn the_structure_pass_takes_the_split_program() {
        let p = split_words(&GUARDED).unwrap();
        let st = crate::structure::structure(&p).unwrap();
        // The branch is one on a lane mask (either copy's bit); the moves keep their own guards.
        assert!(st.wave_any[0].is_some());
        let guards = &st.guards[1];
        assert_ne!(guards[0], guards[1]);
    }

    /// s_cselect_b64 s[16:17], s[12:13], s[14:15]: each half chosen by the same SCC, which stays.
    #[test]
    fn a_mask_chosen_by_scc_is_chosen_half_by_half() {
        let p = split_words(&[0x8590_0E0C, S_ENDPGM]).unwrap();
        assert_eq!(names(&p, 0), ["s_mov_b32", "s_cselect_b32", "s_cselect_b32", "s_endpgm"]);
        let [_, lo, hi, _] = &p.blocks[0].insts[..] else { panic!() };
        assert!(lo.write(Reg::S(16)).is_some() && lo.read(Reg::S(12)).is_some() && lo.read(Reg::S(14)).is_some());
        assert!(hi.write(Reg::S(17)).is_some() && hi.read(Reg::S(13)).is_some() && hi.read(Reg::S(15)).is_some());
        assert_eq!(lo.read(Reg::Scc), hi.read(Reg::Scc));
        assert!(lo.write(Reg::Scc).is_none() && hi.write(Reg::Scc).is_none());
    }

    /// s_wqm_b64 s[20:21], s[16:17]: whole quads of each half, SCC from both.
    #[test]
    fn whole_quads_are_taken_in_each_half() {
        let p = split_words(&[0xBE94_0A10, S_ENDPGM]).unwrap();
        assert_eq!(names(&p, 0), ["s_mov_b32", "s_wqm_b32", "s_wqm_b32", "s_or_b32", "s_endpgm"]);
        let [_, lo, hi, both, _] = &p.blocks[0].insts[..] else { panic!() };
        assert!(lo.write(Reg::S(20)).is_some() && lo.read(Reg::S(16)).is_some());
        assert!(hi.write(Reg::S(21)).is_some() && hi.read(Reg::S(17)).is_some());
        assert!(both.read(Reg::S(20)).is_some() && both.read(Reg::S(21)).is_some() && both.write(Reg::Scc).is_some());
    }

    /// s_ff1_i32_b64 s18, s[16:17]: the low half's first bit, else the high half's and 32, else -1.
    #[test]
    fn the_first_bit_of_a_mask_is_looked_for_in_the_low_half_first() {
        let p = split_words(&[0xBE92_1410, S_ENDPGM]).unwrap();
        assert_eq!(
            names(&p, 0),
            [
                "s_mov_b32", "s_mov_b32", "s_mov_b32", "s_ff1_i32_b32", "s_add_i32", "s_cmp_lg_u32", "s_cselect_b32",
                "s_ff1_i32_b32", "s_cmp_lg_u32", "s_cselect_b32", "s_endpgm",
            ]
        );
        let insts = &p.blocks[0].insts;
        assert!(insts[1].read(Reg::S(16)).is_some() && insts[2].read(Reg::S(17)).is_some());
        assert!(insts[9].write(Reg::S(18)).is_some());
        // nothing but the last instruction writes a register of the program's
        assert!(insts[1..9].iter().all(|i| i.writes.iter().all(|w| !matches!(w.0, Reg::S(c) if c < 108))));
    }

    /// s_ff1_i32_b64 with SCC still wanted (s_cselect_b32 s0, s1, s2 after it): SCC is kept in
    /// a scalar over the questions and asked back, so the later choice reads what it held.
    #[test]
    fn the_first_bit_is_looked_for_around_an_scc_still_wanted() {
        let p = split_words(&[0xBE92_1410, 0x8500_0201, S_ENDPGM]).unwrap();
        let n = names(&p, 0);
        assert_eq!((n[1], n[n.len() - 3], n[n.len() - 2]), ("s_cselect_b32", "s_cmp_lg_u32", "s_cselect_b32"));
        let insts = &p.blocks[0].insts;
        let (kept, back, later) = (&insts[1], &insts[insts.len() - 3], &insts[insts.len() - 2]);
        let Fields::Sop { dst: Some(Operand::Scalar { code, .. }), .. } = kept.fields else { panic!() };
        assert!(back.read(Reg::S(code)).is_some());
        assert_eq!(later.read(Reg::Scc), back.write(Reg::Scc));
    }

    /// v_cmp_gt_u32 vcc, 5, v0; s_and_saveexec_b64 s[2:3], vcc; s_cbranch_execz +1;
    /// v_mov_b32 v1, 7; s_cselect_b32 s4, 1, 0; s_endpgm: SCC from the saveexec is still read after the
    /// branch; the branch asks "EXEC not empty" again, the answer SCC already holds.
    #[test]
    fn an_exec_branch_keeps_the_saveexecs_scc() {
        let p = split_words(&[0x7D88_0085, 0xBE82_246A, 0xBF88_0001, 0x7E02_0287, 0x8584_8081, S_ENDPGM]).unwrap();
        let blocks: Vec<Vec<&str>> = (0..p.blocks.len()).map(|b| names(&p, b)).collect();
        assert!(blocks.iter().flatten().any(|n| *n == "s_cselect_b32"), "{blocks:?}");
        assert!(blocks[0].contains(&"s_cbranch_scc0"), "{blocks:?}");
    }

    /// v_cmp_gt_u32 vcc, 5, v0; s_cbranch_vccz +1; v_mov_b32 v1, 7; s_cselect_b32 s4, 1, 0: SCC from before
    /// is still wanted and a VCC question would change it: refused.
    #[test]
    fn a_vcc_branch_over_a_wanted_scc_is_refused() {
        let r = split_words(&[0xBF06_8180, 0x7D88_0085, 0xBF86_0001, 0x7E02_0287, 0x8584_8081, S_ENDPGM]);
        assert!(matches!(r, Err(ShaderError::Unsupported { what: "s_cbranch_vccz", .. })), "{r:?}");
    }

    /// v_add_f64 v[2:3], v[4:5], v[2:3]: there twice, the second copy on v[10:11] and v[12:13] (8 VGPRs on).
    #[test]
    fn a_double_add_is_there_twice() {
        let p = split_words(&[0xD564_0002, 0x0002_0504, S_ENDPGM]).unwrap();
        assert_eq!(names(&p, 0), ["s_mov_b32", "v_add_f64", "v_add_f64", "s_endpgm"]);
        assert!(p.blocks[0].insts[2].write(Reg::V(10)).is_some() && p.blocks[0].insts[2].read(Reg::V(12)).is_some());
    }

    /// image_load v2, v[0:1], s[24:31] dmask:0x1 dim:2D: there twice, the second copy with its
    /// own address and data registers and the same image.
    #[test]
    fn an_image_load_is_there_twice() {
        let p = split_words(&[0xF000_1108, 0x0006_0200, S_ENDPGM]).unwrap();
        assert_eq!(names(&p, 0), ["s_mov_b32", "image_load", "image_load", "s_endpgm"]);
        let [_, first, second, _] = &p.blocks[0].insts[..] else { panic!() };
        assert!(first.write(Reg::V(2)).is_some() && first.read(Reg::V(0)).is_some() && first.read(Reg::V(1)).is_some());
        assert!(second.write(Reg::V(10)).is_some() && second.read(Reg::V(8)).is_some() && second.read(Reg::V(9)).is_some());
        assert!(first.read(Reg::S(24)).is_some() && second.read(Reg::S(24)).is_some());
        assert_ne!(first.read(Reg::S(EXEC)), second.read(Reg::S(EXEC)));
    }

    /// `PAIRS_FILE=<container>`: the programs of a shader container, split.
    #[test]
    #[ignore = "needs a container of the title's (PAIRS_FILE)"]
    fn a_container_splits() {
        let bytes = std::fs::read(std::env::var("PAIRS_FILE").unwrap()).unwrap();
        let c = crate::Container::parse(&bytes).unwrap();
        let dxil = c.part(crate::FourCC::DXIL).unwrap();
        for n in crate::native_programs(dxil.data).unwrap() {
            match crate::ir::build_pairs(&n.patched_code(), n.vgprs) {
                Ok(p) => {
                    let insts: usize = p.blocks.iter().map(|b| b.insts.len()).sum();
                    let st = crate::structure::structure(&p);
                    eprintln!("split: {} blocks, {insts} instructions; structure: {:?}", p.blocks.len(), st.as_ref().map(|_| "ok"));
                }
                Err(e) => eprintln!("refused: {e}"),
            }
        }
    }
}
