//! Windows synchronisation objects (mutex/event/semaphore/condition variable)
//! and threads, mapped onto the host. Handles are small integers the guest
//! sees. A spawned thread runs recompiled code from a given RVA with a `param`
//! in RCX, using the same dispatcher as the main thread.
//!
//! D019: semaphores are real counting semaphores (the old CreateSemaphore
//! handed out a permanently-signalled event, so every wait succeeded instantly
//! and a ReleaseSemaphore did nothing — workers busy-spun and lost wakeups
//! were invisible); condition variables are keyed by the guest address of the
//! CONDITION_VARIABLE with a generation counter per wake; thread handles carry
//! a done-flag so WaitForSingleObject/WaitForMultipleObjects can actually wait
//! for a thread to finish.

use crate::dispatch::{GowCpu, GowFunc};
use crate::log::log_line;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};

pub struct SyncObjects {
    next: AtomicU64,
    mutexes: Mutex<HashMap<u64, Arc<Mutex<()>>>>,
    /// (signalled, manual_reset): an auto-reset event is consumed by exactly
    /// one successful wait (Windows semantics). Ignoring bManualReset left
    /// the DxRenderThread's mEventAdd signalled forever, so its consumer
    /// busy-spun a whole core instead of sleeping between commands.
    events: Mutex<HashMap<u64, Arc<(Mutex<(bool, bool)>, Condvar)>>>,
    /// Counting semaphores (D019): handle -> (count, condvar). A wait
    /// decrements and blocks at zero; a release increments and wakes.
    semas: Mutex<HashMap<u64, Arc<(Mutex<i64>, Condvar)>>>,
    /// Condition variables (D019) keyed by the guest address of the
    /// CONDITION_VARIABLE: value is a generation counter. Wake bumps it and
    /// notifies; sleepers wait for it to move (or time out). The guest memory
    /// behind the address is never interpreted, so the engine can initialise
    /// / zero it however it likes.
    cvs: Mutex<HashMap<u64, Arc<(Mutex<u64>, Condvar)>>>,
    /// Guest SRWLock / CRITICAL_SECTION by guest address. These were
    /// no-ops, so concurrent guest threads raced inside the engine's
    /// allocator (pool lock at pool+0x40, descriptor/hash locks) and a
    /// poisoned free-list descriptor made every later alloc return a
    /// low offset. State: (exclusive owner tid, recursion, shared count).
    guest_locks: Mutex<HashMap<u64, Arc<(Mutex<(u64, u32, u32)>, Condvar)>>>,
}

impl SyncObjects {
    pub fn new() -> Self {
        Self {
            next: AtomicU64::new(0x4000),
            mutexes: Mutex::new(HashMap::new()),
            events: Mutex::new(HashMap::new()),
            semas: Mutex::new(HashMap::new()),
            cvs: Mutex::new(HashMap::new()),
            guest_locks: Mutex::new(HashMap::new()),
        }
    }
    pub fn create_mutex(&self) -> u64 {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        self.mutexes.lock().unwrap().insert(id, Arc::new(Mutex::new(())));
        id
    }
    pub fn create_event(&self, manual_reset: bool, signalled: bool) -> u64 {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        self.events.lock().unwrap().insert(id, Arc::new((Mutex::new((signalled, manual_reset)), Condvar::new())));
        id
    }
    /// Create a counting semaphore with `initial` units (D019).
    pub fn create_semaphore(&self, initial: i64) -> u64 {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        crate::glog!("[gow.sync] CreateSemaphore initial={initial} -> 0x{id:x}");
        self.semas.lock().unwrap().insert(id, Arc::new((Mutex::new(initial.max(0)), Condvar::new())));
        id
    }
    /// ReleaseSemaphore(h, count, &prev): add `count` units, wake waiters,
    /// report the previous count. Returns false for an unknown handle.
    pub fn release_semaphore(&self, handle: u64, count: i64, prev: &mut i64) -> bool {
        if count <= 0 { return false; }
        let Some(s) = self.semas.lock().unwrap().get(&handle).cloned() else { return false; };
        let (lock, cv) = &*s;
        let mut c = lock.lock().unwrap();
        *prev = *c;
        *c += count;
        cv.notify_all();
        true
    }
    /// Register (or touch) the condition variable at guest address `addr`
    /// (InitializeConditionVariable): the entry exists so a later wake cannot
    /// be lost between a sleeper's check and its wait.
    pub fn cv_touch(&self, addr: u64) {
        let mut m = self.cvs.lock().unwrap();
        m.entry(addr).or_insert_with(|| Arc::new((Mutex::new(0u64), Condvar::new())));
    }
    /// SleepConditionVariableCS/SRW: wait until the generation at `addr`
    /// moves or the timeout expires. Returns true when woken, false on
    /// timeout.
    fn cv_entry(&self, addr: u64) -> Arc<(Mutex<u64>, Condvar)> {
        let mut m = self.cvs.lock().unwrap();
        m.entry(addr).or_insert_with(|| Arc::new((Mutex::new(0u64), Condvar::new()))).clone()
    }
    /// Current generation at `addr`. cv_wait_release snapshots this BEFORE
    /// releasing the guest lock: Windows releases-and-sleeps atomically, so
    /// a Wake issued by whoever grabs the lock next must wake this sleeper.
    /// Snapshotting after the release lost that wake and an INFINITE sleep
    /// never returned.
    pub fn cv_generation(&self, addr: u64) -> u64 {
        *self.cv_entry(addr).0.lock().unwrap()
    }
    pub fn cv_wait(&self, addr: u64, timeout_ms: u64) -> bool {
        let mine = self.cv_generation(addr);
        self.cv_wait_from(addr, mine, timeout_ms)
    }
    pub fn cv_wait_from(&self, addr: u64, mine: u64, timeout_ms: u64) -> bool {
        let cv = self.cv_entry(addr);
        let (lock, cvd) = &*cv;
        let mut g = lock.lock().unwrap();
        if *g != mine { return true; }
        if timeout_ms == 0 { return false; }
        if timeout_ms == 0xFFFF_FFFF {
            while *g == mine {
                g = cvd.wait(g).unwrap();
            }
            return true;
        }
        let deadline = std::time::Instant::now()
            + std::time::Duration::from_millis(timeout_ms.min(0xFFFF_FFFE));
        while *g == mine {
            let now = std::time::Instant::now();
            if now >= deadline { return false; }
            let (ng, _) = cvd.wait_timeout(g, deadline - now).unwrap();
            g = ng;
        }
        true
    }
    fn guest_lock(&self, addr: u64) -> Arc<(Mutex<(u64, u32, u32)>, Condvar)> {
        let mut m = self.guest_locks.lock().unwrap();
        m.entry(addr)
            .or_insert_with(|| Arc::new((Mutex::new((0, 0, 0)), Condvar::new())))
            .clone()
    }
    /// Acquire a guest SRWLock (exclusive/shared) or CRITICAL_SECTION
    /// (exclusive, recursive) at `addr`, blocking like Windows.
    pub fn lock_acquire(&self, addr: u64, exclusive: bool) {
        if addr == 0 { return; }
        let me = current_tid();
        let l = self.guest_lock(addr);
        let (lock, cv) = &*l;
        let mut st = lock.lock().unwrap();
        loop {
            if exclusive {
                if st.0 == 0 && st.2 == 0 {
                    st.0 = me;
                    st.1 = 1;
                    if addr == 0x142d43bb8 {
                        crate::glog!("[gow.alloccs] acquire me={me} caller_rva=0x{:x}", crate::crashlog::current_rva());
                    }
                    return;
                }
                if st.0 == me {
                    st.1 += 1;
                    return;
                }
            } else if st.0 == 0 || st.0 == me {
                st.2 += 1;
                return;
            }
            // Log long blocks with owner identity: distinguishes parked
            // holder vs recursion leak (run 239 allocator CS).
            let (st2, timeout) = cv.wait_timeout(st, std::time::Duration::from_secs(5)).unwrap();
            st = st2;
            if timeout.timed_out() {
                crate::glog!("[gow.lockwait] addr=0x{addr:x} exclusive={exclusive} me={me} owner={} recursion={} shared={}",
                    st.0, st.1, st.2);
            }
        }
    }
    pub fn lock_release(&self, addr: u64, exclusive: bool) {
        if addr == 0 { return; }
        let me = current_tid();
        let l = self.guest_lock(addr);
        let (lock, cv) = &*l;
        let mut st = lock.lock().unwrap();
        if exclusive {
            if st.0 == me {
                st.1 = st.1.saturating_sub(1);
                if st.1 == 0 {
                    st.0 = 0;
                    if addr == 0x142d43bb8 {
                        crate::glog!("[gow.alloccs] release me={me} caller_rva=0x{:x}", crate::crashlog::current_rva());
                    }
                }
            } else if st.0 != 0 {
                // Release by non-owner: Windows would corrupt; just clear
                // so a mismatched pair cannot wedge the boot forever.
                crate::glog!("[gow.lockrelease] non-owner addr=0x{addr:x} me={me} owner={} recursion={}",
                    st.0, st.1);
                st.0 = 0;
                st.1 = 0;
            }
        } else {
            st.2 = st.2.saturating_sub(1);
        }
        cv.notify_all();
    }
    pub fn lock_try(&self, addr: u64, exclusive: bool) -> bool {
        if addr == 0 { return true; }
        let me = current_tid();
        let l = self.guest_lock(addr);
        let (lock, _cv) = &*l;
        let mut st = lock.lock().unwrap();
        if exclusive {
            if st.0 == 0 && st.2 == 0 {
                st.0 = me;
                st.1 = 1;
                true
            } else if st.0 == me {
                st.1 += 1;
                true
            } else {
                false
            }
        } else if st.0 == 0 || st.0 == me {
            st.2 += 1;
            true
        } else {
            false
        }
    }
    /// SleepConditionVariableCS/SRW with the lock actually released while
    /// sleeping and reacquired before returning (Windows semantics).
    pub fn cv_wait_release(&self, addr: u64, lock_addr: u64, timeout_ms: u64, exclusive: bool) -> bool {
        // Snapshot the generation while still holding the guest lock, so a
        // Wake from the next lock owner cannot slip between release and wait.
        let mine = self.cv_generation(addr);
        // Release all recursion levels, remember to restore.
        let me = current_tid();
        let depth = {
            let l = self.guest_lock(lock_addr);
            let (lock, cv) = &*l;
            let mut st = lock.lock().unwrap();
            let d = if exclusive && st.0 == me { st.1 } else { 0 };
            if exclusive {
                if st.0 == me {
                    st.0 = 0;
                    st.1 = 0;
                }
            } else {
                st.2 = st.2.saturating_sub(1);
            }
            cv.notify_all();
            d
        };
        let woken = self.cv_wait_from(addr, mine, timeout_ms);
        self.lock_acquire(lock_addr, exclusive);
        if exclusive && depth > 1 {
            let l = self.guest_lock(lock_addr);
            let (lock, _cv) = &*l;
            lock.lock().unwrap().1 = depth;
        }
        woken
    }
    /// WakeConditionVariable / WakeAllConditionVariable: bump the generation
    /// and notify. Both use notify_all: a wake-one that races with a new
    /// sleeper is safer over-waking than under-waking.
    pub fn cv_wake(&self, addr: u64, _all: bool) {
        // Create the entry if missing: dropping the wake entirely meant a
        // sleeper that registered afterwards waited for a generation move
        // that had already happened.
        let cv = self.cv_entry(addr);
        let (lock, cvd) = &*cv;
        *lock.lock().unwrap() += 1;
        cvd.notify_all();
    }
    /// Returns true if the object became signalled (WAIT_OBJECT_0), false on a
    /// zero-timeout wait (WAIT_TIMEOUT).
    pub fn wait(&self, handle: u64, timeout_ms: u64) -> bool {
        {
            static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            if N.fetch_add(1, Ordering::Relaxed) < 32 {
                crate::glog!("[gow.sync] Wait h=0x{handle:x} timeout={timeout_ms}");
            }
        }
        let sema = self.semas.lock().unwrap().get(&handle).cloned();
        if let Some(s) = sema {
            let (lock, cv) = &*s;
            let mut c = lock.lock().unwrap();
            if *c > 0 { *c -= 1; return true; }
            if timeout_ms == 0 { return false; }
            if timeout_ms == 0xFFFF_FFFF {
                while *c <= 0 {
                    c = cv.wait(c).unwrap();
                }
                *c -= 1;
                return true;
            }
            let deadline = std::time::Instant::now()
                + std::time::Duration::from_millis(timeout_ms.min(0xFFFF_FFFE));
            while *c <= 0 {
                let now = std::time::Instant::now();
                if now >= deadline { return false; }
                let (nc, _) = cv.wait_timeout(c, deadline - now).unwrap();
                c = nc;
            }
            *c -= 1;
            return true;
        }
        let mutex = self.mutexes.lock().unwrap().get(&handle).cloned();
        if let Some(m) = mutex {
            let _guard = m.lock().unwrap();
            return true;
        }
        let event = self.events.lock().unwrap().get(&handle).cloned();
        if let Some(e) = event {
            let (lock, cv) = &*e;
            let mut s = lock.lock().unwrap();
            // Loop: spurious wakeups and auto-reset races (another waiter
            // consumed the signal first) must re-wait, and INFINITE must
            // not degrade into one 49-day wait_timeout that can return
            // early as a false timeout.
            let deadline = if timeout_ms == 0xFFFF_FFFF { None } else {
                Some(std::time::Instant::now()
                    + std::time::Duration::from_millis(timeout_ms.min(0xFFFF_FFFE)))
            };
            loop {
                if s.0 {
                    if !s.1 { s.0 = false; } // auto-reset: consumed
                    return true;
                }
                match deadline {
                    None => { s = cv.wait(s).unwrap(); }
                    Some(d) => {
                        let now = std::time::Instant::now();
                        if now >= d { return false; }
                        let (ns, _) = cv.wait_timeout(s, d - now).unwrap();
                        s = ns;
                    }
                }
            }
        }
        false
    }
    /// Non-blocking "is this object signalled right now" for
    /// WaitForMultipleObjects (D019). Does not consume anything.
    pub fn poll(&self, handle: u64) -> bool {
        let sema = self.semas.lock().unwrap().get(&handle).cloned();
        if let Some(s) = sema {
            return *s.0.lock().unwrap() > 0;
        }
        let event = self.events.lock().unwrap().get(&handle).cloned();
        if let Some(e) = event {
            return e.0.lock().unwrap().0;
        }
        if self.mutexes.lock().unwrap().contains_key(&handle) {
            return true; // unowned in our model
        }
        false
    }
    /// Atomically check-and-consume one object for WaitForMultipleObjects:
    /// semaphore decrements, auto-reset event clears, manual event and
    /// mutex report signalled without consuming. Returns false (consuming
    /// nothing) when not signalled. The old poll-only multi-wait never
    /// consumed, so a released semaphore signalled every later wait.
    pub fn try_consume(&self, handle: u64) -> bool {
        let sema = self.semas.lock().unwrap().get(&handle).cloned();
        if let Some(s) = sema {
            let mut c = s.0.lock().unwrap();
            if *c > 0 { *c -= 1; return true; }
            return false;
        }
        let event = self.events.lock().unwrap().get(&handle).cloned();
        if let Some(e) = event {
            let mut s = e.0.lock().unwrap();
            if s.0 {
                if !s.1 { s.0 = false; }
                return true;
            }
            return false;
        }
        self.mutexes.lock().unwrap().contains_key(&handle)
    }
    /// Undo a try_consume (wait-all rollback when a later handle raced).
    pub fn unconsume(&self, handle: u64) {
        let sema = self.semas.lock().unwrap().get(&handle).cloned();
        if let Some(s) = sema {
            *s.0.lock().unwrap() += 1;
            s.1.notify_all();
            return;
        }
        self.set_event(handle, true);
    }
    /// Waitable timer = event signalled after a delay. Was unimplemented:
    /// rax residual became the "handle", Wait returned timeout instantly,
    /// and the Async FileIO poll busy-spun millions of cmpxchg/s.
    pub fn create_waitable_timer(&self, manual_reset: bool) -> u64 { self.create_event(manual_reset, false) }
    pub fn set_waitable_timer(&self, handle: u64, delay_ms: u64, period_ms: u64) -> bool {
        let event = self.events.lock().unwrap().get(&handle).cloned();
        let Some(e) = event else { return false };
        std::thread::spawn(move || loop {
            std::thread::sleep(std::time::Duration::from_millis(delay_ms));
            {
                let (lock, cv) = &*e;
                lock.lock().unwrap().0 = true;
                cv.notify_all();
            }
            if period_ms == 0 { break; }
            std::thread::sleep(std::time::Duration::from_millis(period_ms));
            let (lock, _) = &*e;
            lock.lock().unwrap().0 = false;
        });
        true
    }
    pub fn set_event(&self, handle: u64, signalled: bool) {
        let event = self.events.lock().unwrap().get(&handle).cloned();
        if let Some(e) = event {
            let (lock, cv) = &*e;
            lock.lock().unwrap().0 = signalled;
            if signalled { cv.notify_all(); }
        }
    }
    pub fn release_mutex(&self, _handle: u64) {}
}

impl Default for SyncObjects {
    fn default() -> Self { Self::new() }
}

/// Thread table: maps handle -> joinable host thread.
pub struct ThreadTable {
    next: AtomicU64,
    /// handle -> stable guest thread id (GetThreadId, D017).
    tids: Mutex<HashMap<u64, u64>>,
    /// handle -> "thread finished" flag (D019): WaitForSingleObject on a
    /// thread handle waits on this.
    done: Mutex<HashMap<u64, Arc<(Mutex<bool>, Condvar)>>>,
    /// handle -> start gate for a thread created with CREATE_SUSPENDED. The host
    /// thread blocks on it until ResumeThread releases it. The engine creates its
    /// job workers suspended, fills their job structs, and only then resumes
    /// them; running them early made them read uninitialised state and call a
    /// null job pointer (D038).
    gates: Mutex<HashMap<u64, Arc<(Mutex<bool>, Condvar)>>>,
}

impl ThreadTable {
    pub fn new() -> Self {
        Self {
            next: AtomicU64::new(0x8000),
            tids: Mutex::new(HashMap::new()),
            done: Mutex::new(HashMap::new()),
            gates: Mutex::new(HashMap::new()),
        }
    }

    /// ResumeThread(handle): open the start gate. Returns the previous suspend
    /// count (1 if it was suspended, 0 if it was already running).
    pub fn resume(&self, handle: u64) -> u64 {
        let Some(g) = self.gates.lock().unwrap().get(&handle).cloned() else { return 0 };
        let (lock, cv) = &*g;
        let mut started = lock.lock().unwrap();
        let prev = if *started { 0 } else { 1 };
        *started = true;
        cv.notify_all();
        prev
    }

    /// SuspendThread(handle): close the gate again (best effort). Returns the
    /// previous suspend count.
    pub fn suspend(&self, handle: u64) -> u64 {
        let Some(g) = self.gates.lock().unwrap().get(&handle).cloned() else { return 0 };
        let (lock, _cv) = &*g;
        let mut started = lock.lock().unwrap();
        let prev = if *started { 0 } else { 1 };
        *started = false;
        prev
    }

    /// Spawn a guest thread running recompiled code at `start_rva` with `param`
    /// in RCX. When `suspended` is true the host thread blocks on its gate until
    /// `resume(handle)` is called (CREATE_SUSPENDED semantics). The guest
    /// function table must already be installed.
    pub unsafe fn spawn(&self, parent: *mut GowCpu, start_rva: u64, param: u64) -> u64 {
        self.spawn_ex(parent, start_rva, param, false)
    }

    pub unsafe fn spawn_ex(&self, parent: *mut GowCpu, start_rva: u64, param: u64, suspended: bool) -> u64 {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        // The engine's thread struct pointer arrives as the _beginthreadex arg.
        // A small value (i*0x80) means its backing array was allocated at 0 — a
        // failed allocation upstream — so record the guest return address of the
        // _beginthreadex call to locate the spawner.
        let caller_ra = {
            let sp = (*parent).gpr.rsp;
            if crate::dispatch::plausible_mem(sp, 8) { *(sp as *const u64) } else { 0 }
        };
        if param < 0x1000 {
            crate::glog!("[gow.thread] SUSPECT param=0x{param:x} (base-0 array?) caller_ra=0x{caller_ra:x} caller_rva=0x{:x}",
                caller_ra.wrapping_sub((*parent).image_base));
        }
        // Assign the thread's guest id up front so GetThreadId(handle) and the
        // thread's own GetCurrentThreadId() agree (D017).
        let tid = crate::win32::alloc_tid();
        self.tids.lock().unwrap().insert(id, tid);
        let finished = Arc::new((Mutex::new(false), Condvar::new()));
        self.done.lock().unwrap().insert(id, finished.clone());
        // Start gate: open immediately unless created suspended.
        let gate = Arc::new((Mutex::new(!suspended), Condvar::new()));
        self.gates.lock().unwrap().insert(id, gate.clone());
        let image_base = (*parent).image_base;
        let image_size = (*parent).image_size as usize;
        let map: Vec<(u32, GowFunc)> = (*parent).func_map.iter().map(|(k, v)| (*k, *v)).collect();
        std::thread::spawn(move || {
            crate::win32::set_current_tid(tid);
            // Wait for ResumeThread when the creator asked for CREATE_SUSPENDED.
            {
                let (lock, cv) = &*gate;
                let mut started = lock.lock().unwrap();
                while !*started {
                    started = cv.wait(started).unwrap();
                }
            }
            if crate::dispatch::plausible_mem(param + 0x10, 8) {
                let f = unsafe { *((param + 0x10) as *const u64) };
                log_line(&format!("[gow.thread] resumed param=0x{param:x} [param+0x10]=0x{f:x} tid={tid}"));
            }
            let cpu = GowCpu::new(image_base, image_size);
            let c = Box::into_raw(cpu);
            for (rva, f) in map { (*c).func_map.insert(rva, f); }
            // THREAD_ATTACH TLS callbacks before the thread proc, exactly
            // like Windows: per-thread engine state registers here.
            crate::dispatch::run_tls_callbacks(c, 2);
            (*c).gpr.rcx = param;
            log_line(&format!("[gow.thread] start rva=0x{start_rva:x} param=0x{param:x} caller_rva=0x{:x} tid={tid}",
                crate::crashlog::current_rva()));
            crate::dispatch::gow_run(c, start_rva as u32);
            crate::dispatch::run_tls_callbacks(c, 3);
            *finished.0.lock().unwrap() = true;
            finished.1.notify_all();
            drop(Box::from_raw(c));
        });
        id
    }

    /// The stable guest id behind a CreateThread handle (GetThreadId).
    /// The -2 pseudo-handle (GetCurrentThread) resolves to the caller.
    pub fn thread_id(&self, handle: u64) -> u64 {
        if handle == u64::MAX - 1 {
            return crate::win32::tid();
        }
        self.tids.lock().unwrap().get(&handle).copied().unwrap_or(0)
    }

    /// DuplicateHandle on the -2 pseudo-handle: mint a real handle bound
    /// to the calling thread's stable id, like Windows. The engine's
    /// static initializer duplicates the main thread handle and records
    /// GetThreadId(dup) as the main-thread id; copying -2 (or the old
    /// -1) verbatim made that id 0, so every IsMainThread check failed
    /// and Lua Spawn aborted "must occur on main thread".
    pub fn register_current(&self) -> u64 {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        self.tids.lock().unwrap().insert(id, crate::win32::tid());
        id
    }

    /// Is this handle one of our thread handles? (D019)
    pub fn is_thread(&self, handle: u64) -> bool {
        self.done.lock().unwrap().contains_key(&handle)
    }

    /// Has the thread behind this handle finished? (D019)
    pub fn poll_done(&self, handle: u64) -> bool {
        self.done.lock().unwrap().get(&handle).map(|f| *f.0.lock().unwrap()).unwrap_or(false)
    }

    /// Wait for the thread behind this handle to finish. Returns false for an
    /// unknown handle or a timeout. (D019)
    pub fn wait_done(&self, handle: u64, timeout_ms: u64) -> bool {
        let Some(f) = self.done.lock().unwrap().get(&handle).cloned() else { return false; };
        let (lock, cv) = &*f;
        let mut d = lock.lock().unwrap();
        if *d { return true; }
        if timeout_ms == 0 { return false; }
        if timeout_ms == 0xFFFF_FFFF {
            while !*d {
                d = cv.wait(d).unwrap();
            }
            return true;
        }
        let deadline = std::time::Instant::now()
            + std::time::Duration::from_millis(timeout_ms.min(0xFFFF_FFFE));
        while !*d {
            let now = std::time::Instant::now();
            if now >= deadline { return false; }
            let (nd, _) = cv.wait_timeout(d, deadline - now).unwrap();
            d = nd;
        }
        true
    }
}

impl Default for ThreadTable {
    fn default() -> Self { Self::new() }
}

#[cfg(test)]
mod tests {
    #[test]
    fn duplicated_current_thread_handle_resolves_to_caller_id() {
        // Engine static init: DuplicateHandle(GetCurrentThread()) then
        // GetThreadId(dup) recorded as main-thread id. Verbatim pseudo-
        // handle copy made it 0 and Spawn aborted off-main-thread.
        let table = super::ThreadTable::new();
        let dup = table.register_current();
        assert_ne!(dup, u64::MAX);
        assert_ne!(dup, u64::MAX - 1);
        assert_eq!(table.thread_id(dup), crate::win32::tid());
        assert_eq!(table.thread_id(u64::MAX - 1), crate::win32::tid());
        assert_eq!(table.thread_id(u64::MAX), 0);
    }

    #[test]
    fn auto_reset_event_is_consumed_by_one_wait() {
        // DxRenderThread creates its events CreateEventA(0,0,0,0): auto-reset.
        // Treating them as manual-reset left mEventAdd signalled forever and
        // the render consumer busy-spun a core.
        let sync = super::SyncObjects::new();
        let h = sync.create_event(false, false);
        sync.set_event(h, true);
        assert!(sync.wait(h, 0));
        assert!(!sync.wait(h, 0), "second wait must block/timeout: signal consumed");
        // Manual-reset stays signalled until ResetEvent.
        let m = sync.create_event(true, true);
        assert!(sync.wait(m, 0));
        assert!(sync.wait(m, 0));
        sync.set_event(m, false);
        assert!(!sync.wait(m, 0));
    }

    #[test]
    fn wait_multiple_consume_semaphore_and_event() {
        let sync = super::SyncObjects::new();
        let sem = sync.create_semaphore(1);
        assert!(sync.try_consume(sem));
        assert!(!sync.try_consume(sem), "semaphore unit must be consumed");
        sync.unconsume(sem);
        assert!(sync.try_consume(sem));
        let ev = sync.create_event(false, true);
        assert!(sync.try_consume(ev));
        assert!(!sync.try_consume(ev));
    }

    #[test]
    fn cv_wake_between_release_and_wait_is_not_lost() {
        // Sleeper holds guest lock, snapshots generation, releases, and the
        // waker (next lock owner) wakes before the sleeper actually waits.
        // cv_wait_from with the pre-release snapshot must return at once.
        let sync = super::SyncObjects::new();
        let mine = sync.cv_generation(0x1234);
        sync.cv_wake(0x1234, false);
        assert!(sync.cv_wait_from(0x1234, mine, 0xFFFF_FFFF));
        // Wake on an address nobody touched yet is not dropped either.
        let mine2 = sync.cv_generation(0x5678);
        sync.cv_wake(0x9999, true);
        assert!(!sync.cv_wait_from(0x5678, mine2, 10));
    }

    #[test]
    fn waiting_on_semaphore_does_not_block_creating_another() {
        // wait() held the semas map lock across the condvar block (temporary
        // guard in the if-let scrutinee), so CreateSemaphore on the main
        // thread deadlocked behind a waiting worker.
        let sync = std::sync::Arc::new(super::SyncObjects::new());
        let h = sync.create_semaphore(0);
        let s2 = sync.clone();
        let waiter = std::thread::spawn(move || s2.wait(h, 500));
        std::thread::sleep(std::time::Duration::from_millis(50));
        let start = std::time::Instant::now();
        let h2 = sync.create_semaphore(1);
        assert_ne!(h2, 0);
        assert!(start.elapsed() < std::time::Duration::from_millis(200),
            "create blocked behind waiter for {:?}", start.elapsed());
        assert!(!waiter.join().unwrap());
    }
}


thread_local! {
    /// Lock-ownership identity. Fibers share the OS thread in Windows,
    /// so CRITICAL_SECTION recursion follows the fiber baton, not the
    /// host thread (each guest fiber has its own host thread here).
    /// fibers::switch transfers this identity to the target.
    static LOCK_TID: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

pub fn lock_tid() -> u64 {
    LOCK_TID.with(|t| {
        let v = t.get();
        if v != 0 { return v; }
        let n = crate::win32::alloc_tid();
        t.set(n);
        n
    })
}

pub fn set_lock_tid(v: u64) {
    if v != 0 {
        LOCK_TID.with(|t| t.set(v));
    }
}

fn current_tid() -> u64 {
    lock_tid()
}
