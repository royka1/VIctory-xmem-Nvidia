//! The title's four calls into the console's ray-tracing structure builder
//! (`XboxBvhBuilder.dll`: prebuild sizes, build, rehydrate, copy), bound to
//! wrappers that tell `victory_gpu::rt_report` what each call names and
//! then call the DLL as the title would (`VICTORY_HOST_RT=report` or `1`,
//! which has the host build bottom levels as well, `victory_gpu::host_rt`;
//! else the imports are bound to the DLL as before). Nothing the DLL is
//! given or answers changes.
//!
//! The four are methods of the builder's class (`this` first). Every
//! argument is passed on as the register or stack word it came in as; the
//! prebuild's answer (24 bytes at `info`) is read after the DLL wrote it.

use std::sync::atomic::{AtomicUsize, Ordering};

use victory_loader::{ImportResolver, Provenance, Resolution};
use victory_pe::ImportSymbol;

/// The exports wrapped, by the start of their decorated names.
const NAMES: [&str; 4] = [
    "?GetRaytracingAccelerationStructurePrebuildInfo@XboxBvhBuilder@@",
    "?BuildRaytracingAccelerationStructureBatched2X@XboxBvhBuilder@@",
    "?RehydrateRaytracingAccelerationStructureBatched2X@XboxBvhBuilder@@",
    "?CopyRaytracingAccelerationStructure@XboxBvhBuilder@@",
];
const PREBUILD: usize = 0;
const BUILD: usize = 1;
const REHYDRATE: usize = 2;
const COPY: usize = 3;

/// The DLL's exports the wrappers call, as the title's imports were bound.
static ORIGINALS: [AtomicUsize; 4] = [const { AtomicUsize::new(0) }; 4];

type Call4 = extern "system" fn(usize, usize, usize, usize) -> usize;
type Call5 = extern "system" fn(usize, usize, usize, usize, usize) -> usize;

fn original4(i: usize) -> Call4 {
    // SAFETY: a wrapper is bound only once its original is stored, and each
    // has the DLL export's shape (four or five words; see the module comment).
    unsafe { std::mem::transmute::<usize, Call4>(ORIGINALS[i].load(Ordering::Acquire)) }
}

fn original5(i: usize) -> Call5 {
    // SAFETY: as in `original4`.
    unsafe { std::mem::transmute::<usize, Call5>(ORIGINALS[i].load(Ordering::Acquire)) }
}

/// The DLL's prebuild of the inputs at `inputs`, for `this` builder.
fn console_sizes(this: usize, inputs: u64) -> [u64; 3] {
    let mut info = [0u64; 3];
    original4(PREBUILD)(this, inputs as usize, 0, info.as_mut_ptr() as usize);
    info
}

extern "system" fn prebuild(this: usize, inputs: usize, stream: usize, info: usize) -> usize {
    let r = original4(PREBUILD)(this, inputs, stream, info);
    if info != 0 {
        // SAFETY: the title's 24-byte answer, which the DLL has just written.
        let answer = unsafe { (info as *const [u64; 3]).read_unaligned() };
        victory_gpu::rt_report::prebuilt(inputs as u64, stream as u64, answer);
    }
    r
}

extern "system" fn build(this: usize, list: usize, count: usize, descs: usize) -> usize {
    victory_gpu::rt_report::built(count as u32, descs as u64, &|inputs| {
        console_sizes(this, inputs)
    });
    victory_gpu::host_rt::seen(list, count as u32, descs as u64, false);
    original4(BUILD)(this, list, count, descs)
}

extern "system" fn rehydrate(
    this: usize,
    list: usize,
    count: usize,
    descs: usize,
    cpu: usize,
) -> usize {
    victory_gpu::rt_report::rehydrated(count as u32, descs as u64, &|inputs| {
        console_sizes(this, inputs)
    });
    victory_gpu::host_rt::seen(list, count as u32, descs as u64, true);
    original5(REHYDRATE)(this, list, count, descs, cpu)
}

extern "system" fn copy(
    this: usize,
    list: usize,
    dest: usize,
    source: usize,
    mode: usize,
) -> usize {
    victory_gpu::rt_report::copied(dest as u64, source as u64, mode as u32);
    original5(COPY)(this, list, dest, source, mode)
}

fn wrapper(i: usize) -> usize {
    match i {
        PREBUILD => prebuild as *const () as usize,
        BUILD => build as *const () as usize,
        REHYDRATE => rehydrate as *const () as usize,
        _ => copy as *const () as usize,
    }
}

/// Which of [`NAMES`] an import of `dll` is.
fn which(dll: &str, name: &str) -> Option<usize> {
    let builder = dll
        .trim_end_matches(".dll")
        .trim_end_matches(".DLL")
        .eq_ignore_ascii_case("xboxbvhbuilder");
    if !builder {
        return None;
    }
    NAMES.iter().position(|n| name.starts_with(n))
}

/// Resolves through `inner`, binding the builder's four exports to the
/// wrappers above when `VICTORY_HOST_RT=report` asks for it.
pub struct CountStructures<'a> {
    pub inner: &'a dyn ImportResolver,
}

impl ImportResolver for CountStructures<'_> {
    fn resolve(&self, dll: &str, symbol: &ImportSymbol) -> Resolution {
        let found = self.inner.resolve(dll, symbol);
        let (
            Resolution::Found {
                address,
                provenance: Provenance::Title,
            },
            ImportSymbol::Name { name, .. },
        ) = (&found, symbol)
        else {
            return found;
        };
        let Some(i) = which(dll, name) else {
            return found;
        };
        if *address == 0 || !victory_gpu::rt_report::on() {
            return found;
        }
        let first = ORIGINALS[i].compare_exchange(0, *address, Ordering::AcqRel, Ordering::Acquire);
        if first.is_err_and(|bound| bound != *address) {
            tracing::warn!(
                dll,
                name,
                "host ray tracing: a second builder DLL: its calls are not counted"
            );
            return found;
        }
        tracing::info!(
            name,
            "host ray tracing: the builder's call counted (VICTORY_HOST_RT=report)"
        );
        Resolution::Found {
            address: wrapper(i),
            provenance: Provenance::Title,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_builders_four_calls_are_wrapped() {
        let prebuild = "?GetRaytracingAccelerationStructurePrebuildInfo@XboxBvhBuilder@@QEAAXPEBUD3D12_BUILD@@@Z";
        assert_eq!(which("XboxBvhBuilder.dll", prebuild), Some(PREBUILD));
        assert_eq!(
            which(
                "xboxbvhbuilder.dll",
                "?CopyRaytracingAccelerationStructure@XboxBvhBuilder@@QEAAX@Z"
            ),
            Some(COPY)
        );
        assert_eq!(
            which("XboxBvhBuilder.dll", "??0XboxBvhBuilder@@QEAA@XZ"),
            None
        );
        assert_eq!(which("other.dll", prebuild), None);
    }
}
