//! A top level's instance descriptions as the title writes them (D3D12's,
//! 64 bytes each): the transform (48 bytes), the instance id and mask (the
//! mask in byte 51), the hit group index and flags (the flags in byte 55),
//! then the bottom level's address (title memory, at 56). The host's
//! instances name its own bottom levels instead. Flags are cut to D3D12's
//! four: the title can set 0xC0 there, which D3D12 does not define (after
//! larp's description, GPL-3, the same executable). An instance whose
//! bottom level the host has not built gets mask 0 and no structure. It
//! stays in its place, so instance indices do not move.

/// Bytes of one instance description.
pub(crate) const INSTANCE: usize = 64;
const MASK: usize = 51;
const FLAGS: usize = 55;
const STRUCTURE: usize = 56;
/// D3D12's four instance flags.
const D3D12_FLAGS: u8 = 0x0F;

fn structure(i: &[u8]) -> u64 {
    u64::from_le_bytes(i[STRUCTURE..STRUCTURE + 8].try_into().unwrap())
}

/// What the instances of one top level name, as the title has written them
/// by its call.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Kinds {
    /// A bottom level that stands at that address.
    pub(crate) known: u64,
    /// An address where no bottom level stands.
    pub(crate) unknown: u64,
    /// No structure.
    pub(crate) none: u64,
    /// All 64 bytes 0 (not written, or written later by the card).
    pub(crate) zero: u64,
    /// Flags D3D12 does not define.
    pub(crate) high_flags: u64,
    /// Mask 0: no ray finds it.
    pub(crate) masked: u64,
}

pub(crate) fn classify(src: &[u8], is_bottom: impl Fn(u64) -> bool) -> Kinds {
    let mut k = Kinds::default();
    for i in src.chunks_exact(INSTANCE) {
        if i.iter().all(|&b| b == 0) {
            k.zero += 1;
            continue;
        }
        k.high_flags += u64::from(i[FLAGS] & !D3D12_FLAGS != 0);
        k.masked += u64::from(i[MASK] == 0);
        match structure(i) {
            0 => k.none += 1,
            at if is_bottom(at) => k.known += 1,
            _ => k.unknown += 1,
        }
    }
    k
}

/// The host's instances for the title's `src`: each bottom level's address
/// replaced by the host's (`host_of`), flags cut to D3D12's; with the count
/// of instances whose bottom level the host has not built.
pub(crate) fn translate(src: &[u8], host_of: impl Fn(u64) -> Option<u64>) -> (Vec<u8>, u64) {
    let mut out = src[..src.len() / INSTANCE * INSTANCE].to_vec();
    let mut missing = 0;
    for i in out.chunks_exact_mut(INSTANCE) {
        i[FLAGS] &= D3D12_FLAGS;
        let at = structure(i);
        if at == 0 {
            continue;
        }
        let host = host_of(at).unwrap_or_else(|| {
            missing += 1;
            i[MASK] = 0;
            0
        });
        i[STRUCTURE..].copy_from_slice(&host.to_le_bytes());
    }
    (out, missing)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn instance(structure: u64, mask: u8, flags: u8) -> [u8; INSTANCE] {
        let mut i = [0u8; INSTANCE];
        i[0..4].copy_from_slice(&1.0f32.to_le_bytes());
        i[MASK] = mask;
        i[FLAGS] = flags;
        i[STRUCTURE..].copy_from_slice(&structure.to_le_bytes());
        i
    }

    #[test]
    fn instances_name_the_hosts_bottom_levels_with_d3d12s_flags() {
        let src: Vec<u8> = [
            instance(0x1000, 0xFF, 0xC1),
            instance(0x2000, 0xFF, 0x04),
            instance(0, 0xFF, 0),
        ]
        .concat();
        let (out, missing) = translate(&src, |at| (at == 0x1000).then_some(0xAB00));
        assert_eq!(missing, 1);
        assert_eq!(structure(&out[..64]), 0xAB00);
        assert_eq!((out[FLAGS], out[MASK]), (0x01, 0xFF));
        assert_eq!(structure(&out[64..128]), 0);
        assert_eq!((out[64 + FLAGS], out[64 + MASK]), (0x04, 0));
        assert_eq!(out[128..], src[128..]);
        assert_eq!(out[..48], src[..48]);
    }

    #[test]
    fn instances_are_told_apart_by_what_they_name() {
        let src: Vec<u8> = [
            instance(0x1000, 0xFF, 0xC0),
            instance(0x3000, 0, 0),
            instance(0, 0xFF, 0),
            [0u8; INSTANCE],
        ]
        .concat();
        let k = classify(&src, |at| at == 0x1000);
        assert_eq!(
            k,
            Kinds {
                known: 1,
                unknown: 1,
                none: 1,
                zero: 1,
                high_flags: 1,
                masked: 1
            }
        );
    }
}
