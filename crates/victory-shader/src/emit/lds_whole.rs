//! Programs given (nearly) the group's whole shared memory (32 KiB), not only the
//! size their header gives (`VICTORY_LDS_WHOLE`).
//!
//! The face network's operations (65 programs: matrix products, dot
//! products, reductions, histograms) and the two programs that rebuild a
//! face's normals from its blend shapes use shared memory past their
//! header's size (512 bytes to 16 KiB). Translated with the header's size,
//! those accesses fell past the host's shared array, and the first dwords
//! past it are the translator's own (the order counter of the host halves,
//! then the pair meetings' counters): faces drawn as dark, deformed masks.
//! With nearly the whole 32 KiB the program's accesses stay in its own part and the
//! translator's dwords come after it. After the mandy project (PR #3262) and
//! SandBar's `VICTORY_LDS_BOUNDS_EXEMPT`, whose list this is (16 hex digits
//! of the container's BLAKE3, as run logs name shaders).
//!
//! Off unless asked for (`VICTORY_LDS_WHOLE`: `face`, the programs below; a
//! comma list of 16-hex-digit hashes, those): on driver 620.73 the faces'
//! deformed lips stayed with it, and on 615.71 no deformed faces were seen
//! without it. Part of these programs' translation key ([`revision`]), so
//! that only they are translated anew when it changes.

use std::cell::Cell;

/// The program's part: D3D12's most for a thread group (32 KiB, which the DXIL
/// validator holds a program to) less room for the translator's own dwords after it
/// (the order counter, the pair meetings' and the exchange's: at most ~50 dwords for a
/// group of 1,024). The mandy project gives these programs the whole 32 KiB; with ours
/// after it, 14 of them failed validation ("Total Thread Group Shared Memory").
pub const WHOLE_BYTES: u32 = (32 << 10) - 512;

const FACE_PROGRAMS: [&str; 25] = [
    "38a65783327c30b6", "60c4f9d76c3aed89", "3eed5349508763fb", "25c0eac2493ca478",
    "f8425d3c03df62a0", "44679bc29abcf17a", "d603b4c3b6505026", "3931481a3e2ff49f",
    "7031554d409c394f", "e72489e94f2e167a", "e52a6557e730c889", "c41ee78453b1eed8",
    "fcbb2e25040a325b", "24a83bd1f400880f", "6b1ec09dad51d662", "95efe597345a9e17",
    "e45172602f6280b6", "0709e8356abd9082", "e4576c6eca0f8ce3", "6831220e1ed5878f",
    "433e7b2c5496ceea", "7de0f9db96ddd295", "3d65925d7cd4a39a", "7ae4af7c4309b836",
    "e4a7e088c7780ce8",
];

fn named() -> &'static [String] {
    static NAMED: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    NAMED.get_or_init(|| list(crate::envs::var("VICTORY_LDS_WHOLE").ok().as_deref()))
}

/// The hashes `value` names (whole 16-hex-digit hashes only, so a short
/// entry cannot name every program it begins).
fn list(value: Option<&str>) -> Vec<String> {
    match value.map(str::trim) {
        None => Vec::new(),
        Some("face") => FACE_PROGRAMS.map(String::from).into(),
        Some(v) => v
            .split(',')
            .map(|h| h.trim().to_ascii_lowercase())
            .filter(|h| h.len() == 16 && h.bytes().all(|b| b.is_ascii_hexdigit()))
            .collect(),
    }
}

/// Whether `container` is one of the programs named.
pub fn applies_to(container: &[u8]) -> bool {
    let named = named();
    !named.is_empty() && {
        let hash = blake3::hash(container).to_hex();
        named.iter().any(|n| hash.starts_with(n.as_str()))
    }
}

/// The translation key's part for the programs this applies to.
pub fn revision() -> String {
    format!("victory lds whole 1 {}", WHOLE_BYTES)
}

thread_local! {
    static ON: Cell<bool> = const { Cell::new(false) };
}

/// Runs `f` (a lowering) with the program's shared memory taken whole or not.
pub(super) fn with<T>(on: bool, f: impl FnOnce() -> T) -> T {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            ON.set(self.0);
        }
    }
    let _restore = Restore(ON.replace(on));
    f()
}

/// Whether the program being lowered on this thread takes the whole 32 KiB.
pub(super) fn on() -> bool {
    ON.get()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unset_is_none_face_is_the_face_programs_and_zero_or_short_entries_are_none() {
        assert!(list(None).is_empty());
        assert_eq!(list(Some("face")).len(), 25);
        assert!(list(Some("0")).is_empty());
        assert!(list(Some("95efe5")).is_empty());
        assert_eq!(list(Some("95EFE597345A9E17, 0")), vec!["95efe597345a9e17".to_owned()]);
    }

    #[test]
    fn the_flag_is_put_back_after_a_lowering() {
        assert!(!on());
        let inner = with(true, on);
        assert!(inner);
        assert!(!on());
    }
}
