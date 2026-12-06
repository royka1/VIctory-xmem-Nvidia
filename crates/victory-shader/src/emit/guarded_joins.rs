//! Programs known to translate differently since the resource tracer counts
//! an access's own lane guard (`resource::Tracer::descriptor` and `live`),
//! given a translation key of their own ([`revision`]) so that they are
//! translated anew without every other program.
//!
//! The transmission prefilter (2da4beb386509b77) had no 32-lane form before: its descriptor at a join
//! was "neither loaded nor built" while an edge only lanes that skip the
//! access take stayed live, so it kept the 64-lane form NVIDIA refuses and
//! was never run (the transmission buffer stayed empty: black squares at
//! eyes, skin and alpha). After TrustNo1/Darner's fix of the same.

const PROGRAMS: [&str; 1] = ["2da4beb386509b77"];

/// Whether `container` is one of those programs.
pub fn applies_to(container: &[u8]) -> bool {
    let hash = blake3::hash(container).to_hex();
    PROGRAMS.iter().any(|p| hash.starts_with(p))
}

/// The translation key's part for them.
pub fn revision() -> &'static str {
    "victory guarded joins 1"
}
