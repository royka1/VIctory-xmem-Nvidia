//! Translation switches that name programs, for trying another translation of
//! a few programs without translating every other one anew.
//!
//! A program is named by the first 16 hex digits of its container's BLAKE3, as
//! run logs name shaders. A switch's value is one or more entries separated by
//! `;`, each `<programs>[:<value>]`, where `<programs>` is a comma list of such
//! hashes or `@<file>` (a file of hashes, one or more a line, read once; a
//! Windows path under Wine, e.g. `Z:\home\...`).
//!
//! The translation cache knows nothing of these switches but
//! `VICTORY_RETRANSLATE=<programs>:<tag>`, which gives the programs it names a
//! cache key of their own for each tag: change the tag together with any other
//! switch below, and only those programs are translated again (the rest come
//! from the cache as before). Without it a switch takes effect only for
//! programs not in the cache yet.
//!
//! - `VICTORY_HALVES_SYNC=<programs>`: where a console wave runs as two host
//!   waves that exchange through LDS, every meeting is a group barrier with
//!   all memory fences (not the LDS fence alone), and the exchange gets a
//!   further barrier before its write.
//! - `VICTORY_WAVE_FORM=<programs>:<form>`: a console wave64 compute program
//!   on 32-lane hosts takes this form first, if it translates in it:
//!   `early-outs` (without its early-outs), `skips` (without skips), `local`
//!   (each host wave on its own), `local-any` (the same, every mask per host
//!   wave), `pair` (wave-wide branches, pair barriers).
//! - `VICTORY_F16_ROUND=<programs>:<mode>`: 16-bit float results not as the
//!   host's `f32tof16` rounds them (toward zero on NVIDIA's driver 615, to
//!   nearest on 620.73) but `zero` (toward zero), `nearest` (to nearest, ties
//!   to even, as the console) or `clamp` (the host's, with an overflow of a
//!   finite value kept at the largest half instead of infinity).
//! - `VICTORY_SHADER_TUNE=<programs>[:<bits>]`: forms the translation has but
//!   does not use on this host or by default, for these programs ([`tune`]):
//!   1 the float forms of AMD hosts but `v_fract_f32`'s (`rdna_float`: a
//!   legacy multiply as a product and one comparison, or the product alone
//!   where no factor can be an infinity; min/max without -0's order; med3 as
//!   min of max), 2 a console load's dwords read four a call
//!   (`bitcode::opt::WIDE`), 4 raw view loads reused across blocks
//!   (`bitcode::opt::DOM_LOADS`); no value: all of them.
//! - `VICTORY_D16_TYPED=<programs>:float`: their 16-bit channels of typed
//!   buffer views are not moved as integers (raw bits through a view of
//!   `Unknown` format, which is undefined for a view of a float format and
//!   driver dependent) but as floats through the view's format.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

thread_local! {
    /// The program being translated on this thread ([`with_program`]).
    static PROGRAM: RefCell<String> = const { RefCell::new(String::new()) };
}

/// The 16 hex digits naming `container`.
pub fn hash_of(container: &[u8]) -> String {
    blake3::hash(container).to_hex()[..16].to_owned()
}

/// Runs `f` (a translation) with `container` as the program being translated.
pub(super) fn with_program<T>(container: &[u8], f: impl FnOnce() -> T) -> T {
    struct Restore(String);
    impl Drop for Restore {
        fn drop(&mut self) {
            PROGRAM.with_borrow_mut(|p| *p = std::mem::take(&mut self.0));
        }
    }
    let _restore = Restore(PROGRAM.with_borrow_mut(|p| std::mem::replace(p, hash_of(container))));
    f()
}

type Entries = Vec<(Vec<String>, String)>;

fn hashes_in(text: &str) -> Vec<String> {
    text.split(|c: char| c == ',' || c.is_whitespace())
        .map(|h| h.trim().to_ascii_lowercase())
        .filter(|h| h.len() == 16 && h.bytes().all(|b| b.is_ascii_hexdigit()))
        .collect()
}

/// `value` as entries: the programs each names and its value ("" if none).
fn parse(value: &str, read: impl Fn(&str) -> Option<String>) -> Entries {
    value
        .split(';')
        .filter(|e| !e.trim().is_empty())
        .map(|entry| {
            let entry = entry.trim();
            // `@Z:\path` holds a colon of its own: the value follows the last one, if any
            let (programs, value) = match entry.rsplit_once(':') {
                Some((p, v)) if !(entry.starts_with('@') && p.len() <= 2) => (p, v.to_owned()),
                _ => (entry, String::new()),
            };
            let programs = match programs.strip_prefix('@') {
                Some(file) => hashes_in(&read(file).unwrap_or_default()),
                None => hashes_in(programs),
            };
            (programs, value)
        })
        .collect()
}

/// Switch `var`'s entries, read once (each lowering asks for them, a 16-bit result at a
/// time: shared, not copied).
fn entries(var: &'static str) -> Arc<Entries> {
    static SEEN: OnceLock<Mutex<HashMap<&'static str, Arc<Entries>>>> = OnceLock::new();
    let mut seen = SEEN.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
    seen.entry(var)
        .or_insert_with(|| {
            Arc::new(
                crate::envs::var(var)
                    .ok()
                    .map(|v| parse(&v, |f| std::fs::read_to_string(f).ok()))
                    .unwrap_or_default(),
            )
        })
        .clone()
}

/// The value switch `var` gives program `hash` (`Some("")` when it names the
/// program without a value), if it names it.
pub fn value_for(var: &'static str, hash: &str) -> Option<String> {
    value_in(&entries(var), hash)
}

/// The value `entries` give program `hash`: the first entry naming it.
fn value_in(entries: &Entries, hash: &str) -> Option<String> {
    entries
        .iter()
        .find(|(programs, _)| programs.iter().any(|p| p == hash))
        .map(|(_, value)| value.clone())
}

/// The cache key part of a `VICTORY_RETRANSLATE` tag (none for no tag: a program named
/// without one keeps its key, so the switch cannot be half set).
fn key_part(tag: Option<String>) -> Option<String> {
    tag.filter(|t| !t.is_empty())
        .map(|tag| format!("victory retranslate {tag}"))
}

/// [`value_for`] the program being translated on this thread.
pub(super) fn current(var: &'static str) -> Option<String> {
    let hash = PROGRAM.with_borrow(|p| p.clone());
    if hash.is_empty() {
        return None;
    }
    value_for(var, &hash)
}

/// `VICTORY_SHADER_TUNE`'s bits for the program being translated (0: not named).
pub(super) fn tune() -> u32 {
    match current("VICTORY_SHADER_TUNE") {
        None => 0,
        Some(v) if v.is_empty() => 7,
        Some(v) => v.trim().parse::<u32>().map_or(7, |b| b & 7),
    }
}

/// The cache key part `VICTORY_RETRANSLATE` gives `container`, if any.
pub fn retranslate_tag(container: &[u8]) -> Option<String> {
    let entries = entries("VICTORY_RETRANSLATE");
    if entries.is_empty() {
        return None;
    }
    key_part(value_in(&entries, &hash_of(container)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entries_name_programs_by_list_or_file_with_values() {
        let read = |f: &str| (f == r"Z:\x.txt").then(|| "95efe597345a9e17\n44679bc29abcf17a\n".to_owned());
        let e = parse("95EFE597345A9E17,bad:skips; @Z:\\x.txt:t1;0709e8356abd9082", read);
        assert_eq!(e[0], (vec!["95efe597345a9e17".to_owned()], "skips".to_owned()));
        assert_eq!(
            e[1],
            (vec!["95efe597345a9e17".to_owned(), "44679bc29abcf17a".to_owned()], "t1".to_owned())
        );
        assert_eq!(e[2], (vec!["0709e8356abd9082".to_owned()], String::new()));
        let bare = parse(r"@Z:\x.txt", read);
        assert_eq!(bare[0].1, "");
        assert_eq!(bare[0].0.len(), 2);
    }

    #[test]
    fn unknown_programs_empty_values_and_bad_entries() {
        let e = parse("95efe597345a9e17:t1;44679bc29abcf17a;zz,95efe5:x;;", |_| None);
        assert_eq!(value_in(&e, "95efe597345a9e17").as_deref(), Some("t1"));
        assert_eq!(value_in(&e, "44679bc29abcf17a").as_deref(), Some(""));
        assert_eq!(value_in(&e, "0709e8356abd9082"), None);
        // a short or non-hex entry names nothing (not every program it begins)
        assert_eq!(value_in(&e, "95efe5"), None);
        assert!(parse("", |_| None).is_empty());
        // a file that cannot be read names nothing
        assert!(parse("@Z:\\missing.txt:t", |_| None)[0].0.is_empty());
    }

    #[test]
    fn a_tag_goes_into_the_cache_key_and_no_tag_changes_nothing() {
        let e = parse("95efe597345a9e17:t1;44679bc29abcf17a", |_| None);
        assert_eq!(
            key_part(value_in(&e, "95efe597345a9e17")).as_deref(),
            Some("victory retranslate t1")
        );
        assert_ne!(key_part(Some("t1".into())), key_part(Some("t2".into())));
        assert_eq!(key_part(value_in(&e, "44679bc29abcf17a")), None);
        assert_eq!(key_part(value_in(&e, "0709e8356abd9082")), None);
    }

    #[test]
    fn the_program_is_put_back_after_a_translation() {
        assert!(PROGRAM.with_borrow(|p| p.is_empty()));
        let inner = with_program(b"x", || PROGRAM.with_borrow(|p| p.clone()));
        assert_eq!(inner, hash_of(b"x"));
        assert!(PROGRAM.with_borrow(|p| p.is_empty()));
    }
}
