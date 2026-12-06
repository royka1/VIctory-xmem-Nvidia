//! A guard of the card's memory (`VICTORY_CARD_GUARD`, off by default):
//! one target under the budget the system gives the process, what is on
//! the card by class, and (with `=1`) no new memory for textures the title
//! fills while that would go past the target. After larp's card budget
//! (`cardmem.rs`, GPL-3, the same executable).
//!
//! **The target** is the budget less a sixteenth of it, at least 256 MB
//! (`VICTORY_CARD_GUARD_RESERVE=<n>`: an n-th of it, 16 by default):
//! the budget moves by hundreds of MB while the title runs, and the
//! driver's own use grows with it. Each time the card stood exactly at its
//! budget (3840x2160, 12 GB), the kernel logged a mapping the driver could
//! not insert (NVRM `_gvaspaceMappingInsert`); at 2560x1440, under it,
//! never.
//!
//! **The classes**, as far as the layer can tell them apart (MB, in the
//! line every 10 s):
//! - cache: free space in the texture blocks, the card's for new textures
//!   at no cost;
//! - placeable: title memory pools on the card (`crate::um`), which could
//!   lie in the PC's memory;
//! - the title's: host copies of textures the title fills (streamed);
//! - required: the rest of what the system counts (render targets, depth,
//!   buffers, the driver's own).
//!
//! **What `=1` does.** Textures of blocks: a new block is made only while
//! the use, with what was made since the last look, stays at or under the
//! target. A texture that finds no room in the blocks there are then gets
//! an allocation of its own only while the use is at or under the target;
//! past it, it waits, as one does when admissions close
//! ([`crate::resource::room`]), is asked for again at its next use (it is
//! not refused for good), and the slots that show it show what they would
//! while it waits, until room comes. A smaller copy (fewer
//! levels) was not chosen: a copy with another first level is replaced by
//! a whole one as soon as a view asks for that level
//! (`crate::resource::want_level`), which takes room again a moment later.
//! And idle host copies go sooner: within a reserve (a sixteenth of the
//! budget) of the target, the sweep lets idle copies go as it does past 92 %
//! of the budget. Render targets and buffers are required and never refused.
//! `VICTORY_POOL_SHRINK` is separate.
//!
//! `report` changes nothing: it logs the line, and counts what `=1` would
//! have refused.

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Mode {
    Off,
    Report,
    On,
}

/// `VICTORY_CARD_GUARD`: unset or `0` off, `report`, `1`.
pub(crate) fn mode() -> Mode {
    static MODE: std::sync::OnceLock<Mode> = std::sync::OnceLock::new();
    *MODE.get_or_init(|| {
        let m = parse(std::env::var("VICTORY_CARD_GUARD").ok().as_deref());
        if m != Mode::Off {
            tracing::info!(mode = ?m, "card guard: on (VICTORY_CARD_GUARD)");
        }
        m
    })
}

fn parse(spec: Option<&str>) -> Mode {
    match spec.map(str::trim) {
        None | Some("") | Some("0") => Mode::Off,
        Some("report") => Mode::Report,
        Some("1") => Mode::On,
        Some(other) => {
            tracing::warn!(spec = other, "card guard: VICTORY_CARD_GUARD is not 0, report or 1; off");
            Mode::Off
        }
    }
}

/// The least margin between the budget and the target.
const MARGIN_LEAST: u64 = 256 << 20;

/// `VICTORY_CARD_GUARD_RESERVE`: the margin between the budget and the
/// target as a part of the budget, 1/n (16 by default; 2 to 64).
fn reserve() -> u64 {
    static N: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *N.get_or_init(|| {
        let spec = std::env::var("VICTORY_CARD_GUARD_RESERVE").ok();
        let n = parse_reserve(spec.as_deref());
        if spec.is_some() {
            tracing::info!(part = n, "card guard: the target is the budget less 1/part of it (VICTORY_CARD_GUARD_RESERVE)");
        }
        n
    })
}

fn parse_reserve(spec: Option<&str>) -> u64 {
    match spec.map(str::trim).filter(|s| !s.is_empty()) {
        None => 16,
        Some(s) => match s.parse::<u64>() {
            Ok(n) if (2..=64).contains(&n) => n,
            _ => {
                tracing::warn!(spec = s, "card guard: VICTORY_CARD_GUARD_RESERVE is not 2 to 64; 16");
                16
            }
        },
    }
}

/// What the guard aims to stay under: the budget less an n-th of it
/// ([`reserve`]), at least [`MARGIN_LEAST`].
pub(crate) fn target(budget: u64) -> u64 {
    target_with(budget, reserve())
}

fn target_with(budget: u64, part: u64) -> u64 {
    budget.saturating_sub((budget / part).max(MARGIN_LEAST))
}

/// Whether `used` of `budget` is within a sixteenth of the budget of the
/// target (whatever the target's own margin): idle copies then go as past
/// 92 % of the budget.
pub(crate) fn near(budget: u64, used: u64) -> bool {
    mode() == Mode::On && budget != 0 && used + budget / 16 >= target(budget)
}

/// The last look's budget and use, and what was made for textures since.
static BUDGET: AtomicU64 = AtomicU64::new(0);
static USED: AtomicU64 = AtomicU64::new(0);
static GROWN: AtomicU64 = AtomicU64::new(0);

/// Refused (or, with `report`, would have been) since the start: new blocks,
/// textures' allocations of their own; times the sweep went sooner.
pub(crate) const BLOCK: usize = 0;
pub(crate) const OWN: usize = 1;
const SOONER: usize = 2;
static REFUSED: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

/// The sweep's look at the card (once a second): held for [`may_grow`]
/// until the next, and the line every 10 s.
pub(crate) fn look(memory: Option<[u64; 4]>) {
    if mode() == Mode::Off {
        return;
    }
    let Some([budget, used, ..]) = memory else {
        return;
    };
    BUDGET.store(budget, Relaxed);
    USED.store(used, Relaxed);
    GROWN.store(0, Relaxed);
    if near(budget, used) {
        REFUSED[SOONER].fetch_add(1, Relaxed);
    }
    report(budget, used);
}

/// Whether `bytes` more for textures the title fills keep the use at or
/// under the target (`what`: [`BLOCK`] or [`OWN`]). Always with the guard
/// off or reporting (counted as refused with `report` where `=1` would
/// refuse); with no look yet, too.
pub(crate) fn may_grow(bytes: u64, what: usize) -> bool {
    let m = mode();
    if m == Mode::Off {
        return true;
    }
    let budget = BUDGET.load(Relaxed);
    if budget == 0 {
        return true;
    }
    let may = USED.load(Relaxed) + GROWN.load(Relaxed) + bytes <= target(budget);
    if !may {
        REFUSED[what].fetch_add(1, Relaxed);
    }
    may || m == Mode::Report
}

thread_local! {
    /// The texture this thread asked for last waits for the guard (`=1`),
    /// and is not refused for good ([`take_waiting`]).
    static WAITING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Whether a texture of the title's that would be an allocation of its own
/// may be made now ([`may_grow`] of nothing more): if not, it waits, and
/// the caller hears so from [`take_waiting`].
pub(crate) fn may_make_own() -> bool {
    let may = may_grow(0, OWN);
    if !may {
        WAITING.with(|w| w.set(true));
    }
    may
}

/// Whether the last texture this thread asked for waits for the guard
/// (cleared by asking).
pub(crate) fn take_waiting() -> bool {
    WAITING.with(|w| w.replace(false))
}

/// `bytes` were made for textures since the last look.
pub(crate) fn grew(bytes: u64) {
    if mode() != Mode::Off {
        GROWN.fetch_add(bytes, Relaxed);
    }
}

/// Every 10 s: the target, the use and the distance to the target, what is
/// on the card by class, and what was refused since the start.
fn report(budget: u64, used: u64) {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let now = crate::host::now_ms();
    if now < NEXT.load(Relaxed) {
        return;
    }
    NEXT.store(now + 10_000, Relaxed);
    let mb = |b: u64| b >> 20;
    let target = target(budget);
    let cache = crate::pool::texture_room();
    let placeable = crate::um::live_card_bytes();
    let title = crate::resource::KINDS[1].load(Relaxed);
    let required = used.saturating_sub(cache + placeable + title);
    let refused = REFUSED.each_ref().map(|n| n.load(Relaxed));
    tracing::info!(
        mode = ?mode(),
        budget_mb = mb(budget),
        target_mb = mb(target),
        used_mb = mb(used),
        under_target_mb = mb(target) as i64 - mb(used) as i64,
        cache_mb = mb(cache),
        placeable_mb = mb(placeable),
        title_mb = mb(title),
        required_mb = mb(required),
        blocks_mb = crate::pool::memory()[0],
        blocks_refused = refused[BLOCK],
        own_refused = refused[OWN],
        sweeps_sooner = refused[SOONER],
        "card guard: the card's memory by class against the target (refused counts are since the start; with report, what =1 would have refused)"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_is_a_sixteenth_under_the_budget_at_least_256_mb() {
        let mb = |m: u64| m << 20;
        assert_eq!(target_with(mb(10112), 16), mb(10112) - mb(10112) / 16);
        assert_eq!(target_with(mb(10112), 8), mb(10112) - mb(10112) / 8);
        assert_eq!(target_with(mb(2048), 16), mb(2048) - mb(256));
        assert_eq!(target_with(mb(100), 16), 0);
    }

    #[test]
    fn reserve_is_16_unless_2_to_64() {
        assert_eq!(parse_reserve(None), 16);
        assert_eq!(parse_reserve(Some("")), 16);
        assert_eq!(parse_reserve(Some(" 8 ")), 8);
        assert_eq!(parse_reserve(Some("1")), 16);
        assert_eq!(parse_reserve(Some("65")), 16);
        assert_eq!(parse_reserve(Some("x")), 16);
    }

    #[test]
    fn mode_is_off_unless_report_or_1() {
        assert_eq!(parse(None), Mode::Off);
        assert_eq!(parse(Some("0")), Mode::Off);
        assert_eq!(parse(Some(" report ")), Mode::Report);
        assert_eq!(parse(Some("1")), Mode::On);
        assert_eq!(parse(Some("yes")), Mode::Off);
    }
}
