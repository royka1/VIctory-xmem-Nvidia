//! The synthetic instruction of [`super::super::sites`] as an inline DXIL ray
//! query against the host's structure, under the instruction's lane guard:
//!
//! ```text
//! ray valid (no NaN among t min, t max, origin, direction; t min <= t max):
//!     q = AllocateRayQuery(flags); TraceRayInline(q, t<SLOT_RTAS + k>, flags, mask, ray)
//!     while Proceed(q) {}      (triangles only, all opaque: no candidate to look at)
//!     hit = CommittedStatus(q) == triangle
//! else: a miss
//! output: 1 on a hit, else its value at E (as the walk keeps it)
//! ```
//!
//! After larp's `emit/rayquery.rs` (GPL-3), the query of a site without a
//! candidate body.

use super::super::sites::{self, Meaning, RTAS_VIEWS, SLOT_RTAS, Synthetic, USER_RTAS};
use super::{Bin, Inst, Lower, Reg, Term, V, Why, pred};
use crate::native::RootType;

impl<'a> Lower<'a> {
    /// The query of a site, at E: its outputs in the lanes of the guard.
    pub(super) fn site_query(
        &mut self,
        inst: &Inst,
        b: usize,
        i: usize,
        s: Synthetic,
    ) -> Result<(), Why> {
        let site = sites::site(s.site).ok_or("a ray-query site not in the table")?;
        let guard = self.guard(b, i)?;
        let hit = self.ray_query(inst, s, site, guard)?;
        let one = self.s.m.i32(1);
        for &(reg, meaning) in site.outputs {
            let v = match meaning {
                // (the value at E where it missed, as the walk keeps it)
                Meaning::Hit => {
                    let entry = inst.read(Reg::V(reg)).ok_or("an unread output")?;
                    let entry = self.i32_of(entry)?;
                    self.s.m.select(self.cur, hit, one, entry)
                }
            };
            self.write_placed(inst, Reg::V(reg), v, guard);
        }
        Ok(())
    }

    /// Whether the query of site `s` hit, in the lanes `guard` lets through
    /// (false in the others). Ends in a block of its own (`self.cur`).
    fn ray_query(
        &mut self,
        inst: &Inst,
        s: Synthetic,
        site: &sites::Site,
        guard: Option<V>,
    ) -> Result<V, Why> {
        let (handle, [tmax, ox, oy, oz, dx, dy, dz]) = self.site_ray(inst, s, site)?;
        let tmin = self.s.m.f32(site.tmin.to_bits());
        let fls = self.s.m.bool(false);
        let gate = self.begin_guarded(guard);
        let c = self.cur;
        let valid = self.ray_valid(tmin, tmax, [ox, oy, oz], [dx, dy, dz]);
        let (trace, join) = (self.s.m.new_block(), self.s.m.new_block());
        self.s.m.terminate(c, Term::CondBr(valid, trace, join));
        let (done, hit, _) = self.s.ray_query_opaque(
            trace,
            handle,
            site.flags,
            site.mask,
            [ox, oy, oz],
            tmin,
            [dx, dy, dz],
            tmax,
        );
        self.s.m.terminate(done, Term::Br(join));
        self.cur = join;
        let i1 = self.s.t.i1;
        let phi = self.s.m.phi(join, i1);
        self.s.m.set_phi(phi, vec![(hit, done), (fls, c)]);
        let out = self.end_guarded(gate, &[(phi, fls)]);
        Ok(out[0])
    }

    /// The structure site `s` traces against, and its ray as `inst` (at E)
    /// reads it: t max, origin, direction (floats).
    fn site_ray(
        &mut self,
        inst: &Inst,
        s: Synthetic,
        site: &sites::Site,
    ) -> Result<(V, [V; 7]), Why> {
        let k = sites::view_slot(s.site).ok_or("a ray-query site not in the table")?;
        if k >= u32::from(RTAS_VIEWS) {
            return Err("more structure views in a program than structure slots");
        }
        // The host's structure for the site's view, bound at
        // `t<SLOT_RTAS + k>`; the user-data dword tells the host which view
        // that is.
        let (slot, dword) = self.rtas_view(site.view)?;
        self.host_word(RootType::Other(USER_RTAS + k), slot, dword);
        let handle = self.s.rtas_handle(SLOT_RTAS + k as u8);
        let mut ray = [handle; 7];
        for (x, &r) in ray.iter_mut().zip(&site.ray) {
            let v = inst.read(Reg::V(r)).ok_or("an unread ray register")?;
            let bits = self.i32_of(v)?;
            *x = self.as_float(bits);
        }
        Ok((handle, ray))
    }

    /// Whether the ray is valid: every input ordered, t min <= t max (in
    /// `self.cur`).
    fn ray_valid(&mut self, tmin: V, tmax: V, origin: [V; 3], direction: [V; 3]) -> V {
        let c = self.cur;
        let mut valid = self.s.m.cmp(c, pred::OLE, tmin, tmax);
        for &v in origin.iter().chain(&direction) {
            let ordered = self.s.m.cmp(c, pred::ORD, v, v);
            valid = self.s.m.bin(c, Bin::And, valid, ordered);
        }
        valid
    }

    /// The root parameter slot and table dword of the structure view the
    /// scalar load at `offset` reads.
    fn rtas_view(&mut self, offset: usize) -> Result<(u8, u32), Why> {
        let at = self
            .x
            .p
            .blocks
            .iter()
            .enumerate()
            .find_map(|(b, block)| {
                block
                    .insts
                    .iter()
                    .position(|i| i.machine.offset == offset)
                    .map(|i| (b, i))
            })
            .ok_or("a ray-query site's structure view load is gone")?;
        let a = self
            .scalar
            .get(&at)
            .copied()
            .ok_or("an untracked structure view load")?;
        let rp = *self
            .x
            .native
            .layout
            .get(a.param)
            .ok_or("a structure view not in a table")?;
        if rp.root != RootType::Table || a.dynamic.is_some() || a.offset % 32 != 0 {
            return Err("a structure view not at a fixed place of a table");
        }
        Ok((rp.slot, a.offset / 4))
    }
}
