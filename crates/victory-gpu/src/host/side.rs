//! `VICTORY_SIDE_QUEUE=1` (an experiment): the title's compute-queue
//! submissions run on a second host queue of their own, beside the others,
//! where the card can overlap them with the graphics work.
//!
//! Everything about a flight that is not the card's work stays as with one
//! queue: each flight still signals the host's fence with its own number, in
//! the order they were sent, because a third queue of ours (`order`) waits for
//! each flight's own signal on the queue it ran on and then signals the host's
//! fence. Landing, retiring, read-backs, fence signals and bottom-of-pipe writes
//! see the flights done in the order they were sent, as before, never earlier
//! than the card ran them.
//!
//! What one queue gave for free and two do not, the card's order between
//! flights on different queues, is asked for where it is needed:
//!
//! - A flight whose lists come behind copies of ours (a prelude: uploads,
//!   refreshes of host copies; or the copies in the card's memory) waits for
//!   everything sent on the other queue first, and the other queue's next
//!   flight waits for it: those copies are read and rewritten by both.
//! - A title queue that went past a wait for a memory value met by a flight in
//!   the air (`crate::host::late_met`), where that flight ran on the other
//!   queue, waits for the other queue first ([`route`]'s `sync`).
//!
//! Fence waits between the title's queues are met on the CPU, when the flight
//! that signals has landed: on any queue that is after the card ran it.

use std::cell::Cell;
use std::sync::Mutex;

use windows::Win32::Graphics::Direct3D12::*;

/// Whether the switch is on.
pub(crate) fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_SIDE_QUEUE").is_some_and(|v| v == "1"))
}

pub(crate) struct Side {
    /// The second queue, for the title's compute-queue submissions.
    pub(super) queue: ID3D12CommandQueue,
    /// Waits for the flights' own signals in the order they were sent and
    /// signals the host's fence behind each.
    order: ID3D12CommandQueue,
    /// The flights' own signals: [the main queue, the side queue].
    fences: [ID3D12Fence; 2],
    state: Mutex<State>,
}

// SAFETY: D3D12 queues and fences are free-threaded.
unsafe impl Send for Side {}
// SAFETY: as above.
unsafe impl Sync for Side {}

#[derive(Default)]
struct State {
    /// The last value each queue's fence was signalled to.
    sent: [u64; 2],
    /// Before its next flight, queue `x` waits for the other's fence to reach
    /// `need[x]` (the other ran copies of ours it may read).
    need: [u64; 2],
    /// What queue `x` already waits for of the other's fence.
    waited: [u64; 2],
    /// Since the last frame-rate line: flights by queue, and waits of one
    /// queue for the other (for copies of ours, for a memory value).
    flights: [u64; 2],
    waits: [u64; 2],
}

/// The side queue's objects, if the switch is on and they could be made.
pub(super) fn make(device: &ID3D12Device) -> Option<Side> {
    if !on() {
        return None;
    }
    let made = (|| -> windows::core::Result<Side> {
        // SAFETY: plain object creation on a live device.
        unsafe {
            let desc = D3D12_COMMAND_QUEUE_DESC {
                Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
                ..Default::default()
            };
            Ok(Side {
                queue: device.CreateCommandQueue(&desc)?,
                order: device.CreateCommandQueue(&desc)?,
                fences: [
                    device.CreateFence(0, D3D12_FENCE_FLAG_NONE)?,
                    device.CreateFence(0, D3D12_FENCE_FLAG_NONE)?,
                ],
                state: Mutex::new(State::default()),
            })
        }
    })();
    match made {
        Ok(side) => {
            tracing::info!(
                "the title's compute-queue submissions run on a second host queue (VICTORY_SIDE_QUEUE)"
            );
            Some(side)
        }
        Err(e) => {
            tracing::warn!(error = %e, "no second host queue: one queue for everything");
            None
        }
    }
}

thread_local! {
    /// For the submission being sent by this thread: on the side queue, and
    /// whether its title queue went past a wait met by the other queue.
    static ROUTE: Cell<(bool, bool)> = const { Cell::new((false, false)) };
}

/// Runs `f` (the sending of a submission) with its route.
pub(crate) fn route<T>(side: bool, sync: bool, f: impl FnOnce() -> T) -> T {
    let was = ROUTE.replace((side && on(), sync && on()));
    let done = f();
    ROUTE.set(was);
    done
}

/// The route of the submission this thread sends: (queue 0 or 1, sync).
pub(super) fn current() -> (usize, bool) {
    let (side, sync) = ROUTE.get();
    (usize::from(side), sync)
}

impl Side {
    /// The queue flights of route `x` run on.
    pub(super) fn queue_of<'a>(&'a self, main: &'a ID3D12CommandQueue, x: usize) -> &'a ID3D12CommandQueue {
        if x == 1 { &self.queue } else { main }
    }

    /// Before work of a flight goes to queue `x`: what it has to wait for of
    /// the other queue (everything sent there with `cross`, else what copies
    /// of the other's ask). Called under the host's submission lock, maybe
    /// more than once for one flight.
    pub(super) fn enter(&self, main: &ID3D12CommandQueue, x: usize, cross: bool, why: usize) {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let other = 1 - x;
        let target = if cross { s.sent[other] } else { 0 }.max(s.need[x]);
        if target > s.waited[x] {
            // SAFETY: our queue and fence.
            let _ = unsafe { self.queue_of(main, x).Wait(&self.fences[other], target) };
            s.waited[x] = target;
            s.waits[why] += 1;
        }
    }

    /// Behind a flight's lists on queue `x`: its own signal, then the host's
    /// fence at `number` once it and every flight sent before it are done.
    /// `shared`: it ran copies of ours, which the other queue's next flight
    /// waits for.
    pub(super) fn leave(
        &self,
        main: &ID3D12CommandQueue,
        x: usize,
        shared: bool,
        fence: &ID3D12Fence,
        number: u64,
    ) -> windows::core::Result<()> {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        s.sent[x] += 1;
        s.flights[x] += 1;
        let own = s.sent[x];
        if shared {
            let other = 1 - x;
            s.need[other] = s.need[other].max(own);
        }
        // SAFETY: our queues and fences.
        unsafe {
            self.queue_of(main, x).Signal(&self.fences[x], own)?;
            self.order.Wait(&self.fences[x], own)?;
            self.order.Signal(fence, number)
        }
    }

    pub(super) fn line(&self, frames: f64) {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let (f, w) = (std::mem::take(&mut s.flights), std::mem::take(&mut s.waits));
        drop(s);
        tracing::info!(
            "second host queue per frame: {:.1} flights on the main queue, {:.1} on the side queue; \
             waits of a queue for the other: {:.1} for copies of ours, {:.1} for a memory value",
            f[0] as f64 / frames,
            f[1] as f64 / frames,
            w[0] as f64 / frames,
            w[1] as f64 / frames
        );
    }
}

/// [`Side::enter`]'s `why`: copies of ours, a memory value.
pub(super) const FOR_COPIES: usize = 0;
pub(super) const FOR_VALUE: usize = 1;
