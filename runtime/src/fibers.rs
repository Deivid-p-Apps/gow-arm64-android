//! Cooperative fibers backed by host threads (D040).
//!
//! The engine's job scheduler (Sony `JobManager` on top of the Win32 fiber API)
//! treats `SwitchToFiber` as a *real* coroutine switch: a worker running a job
//! calls `SwitchToFiber(next)` from the *middle* of its execution and expects to
//! be resumed later at exactly that point, with its guest registers and stack
//! intact. The old emulation ran the target fiber as a *nested* `gow_run` call,
//! which only works when a fiber runs to completion — a yield/resume job loop
//! (which is what the scheduler does) deadlocks: the switcher never returns, so
//! the resumer's save/restore is a no-op and the current-fiber slot reads 0.
//!
//! Each fiber here gets its **own host thread** and its own `GowCpu` (guest
//! registers + stack + TEB), and `SwitchToFiber` performs a *handoff*: the
//! calling host thread grants the target's turn and blocks on its own until some
//! fiber grants it back. A fiber therefore stays pinned to one host thread for
//! its whole life, and a switch suspends exactly one thread and resumes exactly
//! one — the same observable behaviour as a stackful coroutine, without needing
//! `swapcontext` (absent from the Termux/bionic libc).

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};

use crate::dispatch::{GowCpu, GowFunc};

/// Fiber handles live in their own range so they are never confused with hostcall
/// thunks (`0x0a00_...`) or host code, and are non-null so the engine can store
/// them in its descriptors.
const FIBER_BASE: u64 = 0x0000_0f00_0000_0000;
const FIBER_STRIDE: u64 = 0x100;

/// One fiber's scheduling cell. `turn` is the baton: only the fiber whose turn
/// is true may run. `return_to` remembers who switched us in, so a fiber whose
/// start routine returns hands control back instead of hanging its thread.
struct Ctl {
    /// Baton state: `parked` = host thread blocked in wait_turn (or not
    /// yet started, for created fibers); `wake` = a grant waiting to be
    /// consumed by that park. A grant to a *running* fiber is dropped:
    /// SwitchToFiber is a rendezvous, not a semaphore. The old bool
    /// baton left a stale `turn=true` on a running fiber, which its
    /// next switch consumed as a premature return -- two fibers then
    /// ran concurrently, batons multiplied/lost, and eventually a job
    /// fiber stayed suspended while main spun in the job wait-help
    /// with outstanding=1 and empty queues (run 230).
    turn: Mutex<Turn>,
    cv: Condvar,
    return_to: AtomicU64,
    /// The fiber's GowCpu (0 until its host thread starts). SwitchToFiber
    /// needs it to hand over the caller's TLS array: on Windows a fiber
    /// shares the TEB/TLS of the thread executing it, so per-thread engine
    /// registration (allocator pool index at TLS+0xc) must follow the
    /// switch, not stay with the fiber's birth thread.
    cpu: AtomicU64,
    /// Lock-ownership identity carried with the baton (see threads::lock_tid).
    lock_tid: AtomicU64,
    /// ConvertThreadToFiber cell: its CPU *is* a thread CPU, whose TLS
    /// array must never be overwritten by an incoming switch.
    is_convert: std::sync::atomic::AtomicBool,
}

#[derive(Clone, Copy)]
struct Turn {
    parked: bool,
    wake: bool,
    /// The fiber is inside switch(), about to park in wait_turn but not
    /// there yet. A grant back to it must not be dropped as "running":
    /// target fiber can run and yield back before the switcher parks,
    /// and dropping that grant parks both sides forever (run 233).
    switching_out: bool,
}

impl Ctl {
    /// Created fiber: parked until first switched to, even if the grant
    /// lands before its host thread reaches wait_turn.
    fn new() -> Self {
        Self { turn: Mutex::new(Turn { parked: true, wake: false, switching_out: false }), cv: Condvar::new(), return_to: AtomicU64::new(0), cpu: AtomicU64::new(0), lock_tid: AtomicU64::new(0), is_convert: std::sync::atomic::AtomicBool::new(false) }
    }

    /// Converted thread fiber: the thread is running, not parked.
    fn new_running() -> Self {
        let c = Self::new();
        c.turn.lock().unwrap().parked = false;
        c
    }

    /// Park until granted the baton, then consume the grant.
    fn wait_turn(&self) {
        let mut t = self.turn.lock().unwrap_or_else(|e| e.into_inner());
        if t.wake {
            t.wake = false;
            t.parked = false;
            t.switching_out = false;
            return;
        }
        t.parked = true;
        t.switching_out = false;
        while !t.wake {
            t = self.cv.wait(t).unwrap_or_else(|e| e.into_inner());
        }
        t.wake = false;
        t.parked = false;
    }

    /// Resume this fiber if it is parked. Returns whether the baton was
    /// accepted. Granting a running fiber is rejected (no stale baton may
    /// survive to short-circuit the target's next switch) -- and the
    /// switcher must then NOT park either: parking after a rejected grant
    /// loses an executor forever, with its job outstanding and every queue
    /// empty (run 246: out20=2, 411 frozen sampler ticks). On Windows the
    /// target of SwitchToFiber is by construction suspended; "running"
    /// here means another executor already has it (or our state is off),
    /// so the only safe move is to keep this executor alive and let the
    /// scheduler observe/retry.
    fn grant(&self) -> bool {
        let mut t = self.turn.lock().unwrap_or_else(|e| e.into_inner());
        if (t.parked || t.switching_out) && !t.wake {
            t.wake = true;
            self.cv.notify_all();
            true
        } else {
            false
        }
    }

    fn is_parked_or_switching_out(&self) -> bool {
        let t = self.turn.lock().unwrap_or_else(|e| e.into_inner());
        t.parked || t.switching_out
    }
}

thread_local! {
    /// The fiber currently executing on this host thread: (handle, ctl).
    static CURRENT: RefCell<Option<(u64, Arc<Ctl>)>> = const { RefCell::new(None) };
}

fn registry() -> &'static Mutex<HashMap<u64, Arc<Ctl>>> {
    static R: OnceLock<Mutex<HashMap<u64, Arc<Ctl>>>> = OnceLock::new();
    R.get_or_init(|| Mutex::new(HashMap::new()))
}

fn next_handle() -> u64 {
    static N: AtomicU64 = AtomicU64::new(1);
    FIBER_BASE + N.fetch_add(1, Ordering::Relaxed) * FIBER_STRIDE
}

fn set_current(handle: u64, ctl: Arc<Ctl>) {
    CURRENT.with(|c| *c.borrow_mut() = Some((handle, ctl)));
}

/// The calling thread's fiber, creating one on first use (the moral equivalent
/// of `ConvertThreadToFiber`).
fn current_or_convert() -> (u64, Arc<Ctl>) {
    CURRENT.with(|c| {
        if let Some(v) = c.borrow().clone() {
            return v;
        }
        let handle = next_handle();
        let ctl = Arc::new(Ctl::new_running());
        registry().lock().unwrap().insert(handle, ctl.clone());
        *c.borrow_mut() = Some((handle, ctl.clone()));
        (handle, ctl)
    })
}

/// CreateFiber(dwStackSize, lpStartAddress, lpParameter): start a host thread
/// that runs `start_rva` with `param` in RCX, parked until first switched to.
pub unsafe fn create(cpu: *mut GowCpu, start_rva: u64, param: u64) -> u64 {
    let c = &*cpu;
    let handle = next_handle();
    let ctl = Arc::new(Ctl::new());
    registry().lock().unwrap().insert(handle, ctl.clone());
    let image_base = c.image_base;
    let image_size = c.image_size as usize;
    let map: Vec<(u32, GowFunc)> = c.func_map.iter().map(|(k, v)| (*k, *v)).collect();
    let rva = start_rva as u32;
    crate::glog!("[gow.fiber] CreateFiber start_rva=0x{start_rva:x} param=0x{param:x} -> handle=0x{handle:x}");
    std::thread::spawn(move || {
        let cpu = GowCpu::new(image_base, image_size);
        let cp = Box::into_raw(cpu);
        ctl.cpu.store(cp as u64, Ordering::Relaxed);
        for (k, f) in map { (*cp).func_map.insert(k, f); }
        (*cp).gpr.rcx = param;
        set_current(handle, ctl.clone());
        ctl.wait_turn(); // parked until the scheduler first switches to us
        crate::threads::set_lock_tid(ctl.lock_tid.load(Ordering::Relaxed));
        crate::glog!("[gow.fiber] run start_rva=0x{rva:x} param=0x{param:x} handle=0x{handle:x}");
        crate::dispatch::gow_run(cp, rva);
        crate::glog!("[gow.fiber] returned start_rva=0x{rva:x} handle=0x{handle:x}");
        // The start routine returned: hand the baton back to whoever ran us.
        let back = ctl.return_to.load(Ordering::Relaxed);
        if back != 0 {
            if let Some(tc) = registry().lock().unwrap().get(&back).cloned() {
                tc.grant();
            }
        }
        // Park this thread forever; the fiber is done.
        let park = Ctl::new();
        park.wait_turn();
    });
    handle
}

/// ConvertThreadToFiber: give the calling thread a fiber handle so other fibers
/// can switch back to it.
pub unsafe fn convert_current(cpu: *mut GowCpu) -> u64 {
    let (h, ctl) = current_or_convert();
    ctl.is_convert.store(true, Ordering::Relaxed);
    ctl.cpu.store(cpu as u64, Ordering::Relaxed);
    h
}

/// Is `handle` one of our fiber handles?
pub fn is_fiber(handle: u64) -> bool {
    handle >= FIBER_BASE && registry().lock().unwrap().contains_key(&handle)
}

/// The calling fiber's handle (GetCurrentFiber), creating one on first use.
pub fn current_handle() -> u64 {
    current_or_convert().0
}

/// SwitchToFiber(lpFiber): suspend the calling fiber and resume `target`.
pub unsafe fn switch(cpu: *mut GowCpu, target: u64) {
    let (my_handle, my_ctl) = current_or_convert();
    if target == my_handle {
        return; // switching to self is a no-op
    }
    let Some(tc) = registry().lock().unwrap().get(&target).cloned() else {
        crate::glog!("[gow.fiber] SwitchToFiber(0x{target:x}) unknown handle (current=0x{my_handle:x})");
        return;
    };
    // Mark switching_out before the prologue (registry/TLS/env): during
    // that window another executor may pick this fiber from the engine
    // pool and switch to it; a grant landing then must be accepted, not
    // dropped as "running" while we go on to park (run 246 window).
    my_ctl.turn.lock().unwrap_or_else(|e| e.into_inner()).switching_out = true;
    // Remember us so a target that returns can hand back.
    tc.return_to.store(my_handle, Ordering::Relaxed);
    my_ctl.cpu.store(cpu as u64, Ordering::Relaxed);
    // Hand the caller thread's TLS array to the target fiber (Windows
    // semantics: TLS belongs to the executing thread). Wait briefly for
    // the fiber's host thread to publish its CPU.
    for _ in 0..5000 {
        if tc.cpu.load(Ordering::Relaxed) != 0 { break; }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    let tcpu = tc.cpu.load(Ordering::Relaxed);
    // Only hand TLS to a suspended target: writing TEB+0x58 of a fiber
    // that is running on another host thread corrupts its allocator
    // pool index / current-fiber slot mid-job.
    if tcpu != 0 && !cpu.is_null() && !tc.is_convert.load(Ordering::Relaxed)
        && tc.is_parked_or_switching_out() {
        let caller_tls = *(((*cpu).teb + 0x58) as *const u64);
        let target_teb = (*(tcpu as *mut GowCpu)).teb;
        if caller_tls != 0 && target_teb != 0 {
            *((target_teb + 0x58) as *mut u64) = caller_tls;
        }
    }
    // Hand off: let the target run, then block until someone grants us again.
    if std::env::var_os("GOW_FIBERTRACE").is_some() {
        let (parked, wake) = {
            let t = tc.turn.lock().unwrap_or_else(|e| e.into_inner());
            (t.parked, t.wake)
        };
        crate::glog!("[gow.fiber] switch from=0x{my_handle:x} to=0x{target:x} target_parked={parked} target_wake={wake} caller_rva=0x{:x}",
            crate::crashlog::current_rva());
    }
    let lt = crate::threads::lock_tid();
    my_ctl.lock_tid.store(lt, Ordering::Relaxed);
    if tc.is_parked_or_switching_out() {
        tc.lock_tid.store(lt, Ordering::Relaxed);
    }
    if !tc.grant() {
        // Target already running elsewhere: do not park. Parking here
        // is how an executor (and its outstanding job) vanished in
        // run 246. Clear switching_out and return as an instant yield.
        static REJECTED: AtomicU64 = AtomicU64::new(0);
        let n = REJECTED.fetch_add(1, Ordering::Relaxed) + 1;
        if n <= 20 || n % 1000 == 0 {
            crate::glog!("[gow.fiber] grant rejected #{n} from=0x{my_handle:x} to=0x{target:x} (target running; switcher stays alive) caller_rva=0x{:x}",
                crate::crashlog::current_rva());
        }
        my_ctl.turn.lock().unwrap_or_else(|e| e.into_inner()).switching_out = false;
        return;
    }
    my_ctl.wait_turn();
    crate::threads::set_lock_tid(my_ctl.lock_tid.load(Ordering::Relaxed));
}

/// ConvertFiberToThread: the calling thread leaves fiber mode; a later
/// ConvertThreadToFiber must mint a fresh handle instead of reviving
/// the old cell (whose baton state belongs to the previous life).
pub fn convert_to_thread() {
    CURRENT.with(|c| *c.borrow_mut() = None);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn grant_to_running_fiber_is_dropped_not_stale() {
        // The run-230 deadlock: A switches to B while B is already
        // running; B's next switch must park B, not consume A's stale
        // grant and keep running concurrently.
        let b = Arc::new(Ctl::new_running());
        b.grant();
        let b2 = b.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            b2.wait_turn();
            tx.send(()).unwrap();
        });
        assert!(rx.recv_timeout(Duration::from_millis(200)).is_err(),
            "wait_turn consumed a stale grant");
        b.grant();
        assert!(rx.recv_timeout(Duration::from_secs(2)).is_ok());
    }

    #[test]
    fn grant_to_running_fiber_is_rejected_so_switcher_stays_alive() {
        // Run 246: switcher parked after its grant was dropped, losing
        // an executor with a job outstanding. grant() must report the
        // rejection so switch() can return instead of parking.
        let b = Ctl::new_running();
        assert!(!b.grant(), "grant to running fiber must be rejected");
        let parked = Ctl::new();
        assert!(parked.grant(), "grant to parked fiber must be accepted");
        assert!(!parked.grant(), "double grant must be rejected");
    }

    #[test]
    fn grant_back_to_switching_out_fiber_is_not_dropped() {
        // Run 233: A switches to B; B yields back before A parks.
        // The grant to A (switching_out, not yet parked) must wake A.
        let a = Ctl::new_running();
        a.turn.lock().unwrap().switching_out = true;
        a.grant();
        a.wait_turn(); // must return immediately, not park forever
    }

    #[test]
    fn grant_before_thread_parks_is_consumed_once() {
        let f = Ctl::new();
        f.grant();
        f.grant(); // double grant: still one wake
        f.wait_turn();
        let f = Arc::new(f);
        let f2 = f.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            f2.wait_turn();
            tx.send(()).unwrap();
        });
        assert!(rx.recv_timeout(Duration::from_millis(200)).is_err());
        f.grant();
        assert!(rx.recv_timeout(Duration::from_secs(2)).is_ok());
    }
}
