//! Host thunks: callable addresses the recompiled guest can `call` that run
//! native Rust instead of guest code.
//!
//! Why this exists: the guest calls COM methods (`IUnknown::QueryInterface`,
//! `IXAudio2::CreateSourceVoice`, `IDXGISwapChain::Present`, ...) through
//! vtables. The guest's calling convention is Microsoft x64 (args in
//! RCX/RDX/R8/R9), but on an arm64 host those "registers" live in the
//! `GowCpu::gpr` file, not in CPU registers. A raw host function pointer cannot
//! receive them. So each virtual method is represented by a *pseudo-address*
//! (in a reserved range); when the generated code calls it, the dispatcher
//! recognises the address, looks up the registered handler and runs it with the
//! `GowCpu` pointer. The handler reads/writes the guest register file itself.

use crate::dispatch::GowCpu;
use std::sync::{Arc, Mutex, OnceLock};

/// Base of the pseudo-address range used for host thunks. Must not overlap the
/// guest image (0x140000000) or real host memory.
pub const THUNK_BASE: u64 = 0x0000_0a00_0000_0000;
const THUNK_STRIDE: u64 = 0x10;

type Handler = Arc<dyn Fn(*mut GowCpu) + Send + Sync>;

static THUNKS: Mutex<Vec<Option<Handler>>> = Mutex::new(Vec::new());

/// Register a handler and return its pseudo-address.
pub fn register<F: Fn(*mut GowCpu) + Send + Sync + 'static>(f: F) -> u64 {
    let mut t = THUNKS.lock().unwrap();
    let idx = t.len() as u64;
    t.push(Some(Arc::new(f)));
    THUNK_BASE + idx * THUNK_STRIDE
}

pub fn is_thunk(addr: u64) -> bool {
    addr >= THUNK_BASE && addr < THUNK_BASE + (THUNKS.lock().unwrap().len() as u64 + 1) * THUNK_STRIDE
}

/// Executable memory ranges of host libraries whose code the guest may call
/// directly (registered by the graphics bridge when it dlopens DXVK). A COM
/// vtable method returned by a backend object lives inside such a range, so the
/// dispatcher must marshal the call instead of treating it as a MISSCALL.
fn host_code_ranges() -> &'static Mutex<Vec<(u64, u64)>> {
    static R: OnceLock<Mutex<Vec<(u64, u64)>>> = OnceLock::new();
    R.get_or_init(|| Mutex::new(Vec::new()))
}

/// Register `[lo, hi)` as callable host code (called for each dlopen'd backend).
pub fn register_host_code(lo: u64, hi: u64) {
    if hi > lo {
        host_code_ranges().lock().unwrap().push((lo, hi));
    }
}

/// Whether `addr` falls inside a registered host-code range.
pub fn is_host_code(addr: u64) -> bool {
    host_code_ranges()
        .lock()
        .unwrap()
        .iter()
        .any(|&(lo, hi)| addr >= lo && addr < hi)
}

/// Run the thunk at `addr` with the given CPU. Returns false if no handler.
pub unsafe fn call(addr: u64, cpu: *mut GowCpu) -> bool {
    if !is_thunk(addr) {
        return false;
    }
    let idx = ((addr - THUNK_BASE) / THUNK_STRIDE) as usize;
    // Clone the handler and DROP the lock before running it: handlers block
    // (WaitForSingleObject) and register new thunks (GetProcAddress), and
    // holding THUNKS across either deadlocks every other thread's import/COM
    // call behind the waiter (main thread stuck in CreateSemaphoreA).
    let handler = {
        let t = THUNKS.lock().unwrap();
        match t.get(idx) {
            Some(Some(h)) => h.clone(),
            _ => return false,
        }
    };
    handler(cpu);
    true
}

/// Build a COM-style vtable: an array of thunk pseudo-addresses laid out at the
/// given indices, with unused slots filled by a shared "not implemented" thunk.
/// Returns the address of the vtable allocation (leaked, lives for the process).
pub fn build_vtable(slots: &[(usize, u64)], len: usize) -> u64 {
    // Per-slot notimpl so the log names the exact method slot called.
    let mut vt = Vec::with_capacity(len);
    for slot in 0..len {
        vt.push(register(move |cpu| unsafe {
            static SEEN: std::sync::LazyLock<std::sync::Mutex<std::collections::HashSet<(u64, usize)>>> =
                std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashSet::new()));
            let this = (*cpu).gpr.rcx;
            let vt_ptr = if this != 0 && crate::dispatch::plausible_mem(this, 8) {
                *(this as *const u64)
            } else { 0 };
            if SEEN.lock().unwrap().insert((vt_ptr, slot)) {
                crate::glog!("[gow.com] unimplemented COM slot={slot} this=0x{this:x} vtable=0x{vt_ptr:x} caller_rva=0x{:x} (E_NOTIMPL)",
                    (*cpu).rip.wrapping_sub((*cpu).image_base));
            }
            (*cpu).gpr.rax = 0x8000_4001; // E_NOTIMPL
        }));
    }
    for (idx, addr) in slots {
        if *idx < len {
            vt[*idx] = *addr;
        }
    }
    let boxed = vt.into_boxed_slice();
    let ptr = boxed.as_ptr() as u64;
    std::mem::forget(boxed);
    ptr
}


/// Wrap a vtable in a COM object allocation `{vtable}` — what the guest
/// receives as `this`. Returning the vtable itself makes the guest read
/// a thunk pseudo-address (0xa000...) as the vtable and fault.
pub fn make_com_object(vtable: u64) -> u64 {
    let obj = Box::new([vtable]);
    Box::into_raw(obj) as u64
}

#[cfg(test)]
mod tests {
    #[test]
    fn handler_can_register_and_block_without_holding_thunk_lock() {
        // A handler that blocks (WaitForSingleObject) or registers a new
        // thunk must not hold the THUNKS mutex: another thread calling any
        // import/COM method would deadlock behind it (main thread stuck in
        // CreateSemaphoreA behind a waiting worker).
        let inner = std::sync::Arc::new(std::sync::Mutex::new(0u64));
        let inner2 = inner.clone();
        let addr = super::register(move |_cpu| {
            let a = super::register(|_c| {});
            *inner2.lock().unwrap() = a;
        });
        let cpu = std::ptr::null_mut(); // handler ignores it
        assert!(unsafe { super::call(addr, cpu) });
        assert_ne!(*inner.lock().unwrap(), 0);
    }
}
