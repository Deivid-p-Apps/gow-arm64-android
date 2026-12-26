//! Dispatcher + guest memory for recompiled x86-64 code.
//!
//! Control-flow model (D008)
//! -------------------------
//! Generated functions call each other with plain C calls (`f_<rva>(cpu)`);
//! intra-function branches become `goto L_<rva>` in the emitted C. Only
//! computed/unknown targets go through `gow_trampoline`/`gow_call_indirect`,
//! and import thunks through `gow_import_call`. `gow_run` is the outermost
//! driver: it dispatches the entry function and returns when the guest entry
//! returns. Guest call/ret are emulated on the guest stack around each C call,
//! so the guest stack depth is bounded by the game itself.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};

pub type GowFunc = unsafe extern "C" fn(*mut GowCpu);

pub const CF: u64 = 1 << 0;
pub const PF: u64 = 1 << 2;
pub const AF: u64 = 1 << 4;
pub const ZF: u64 = 1 << 6;
pub const SF: u64 = 1 << 7;
pub const DF: u64 = 1 << 10;
pub const OF: u64 = 1 << 11;
pub const FLAG_MASK: u64 = CF | PF | AF | ZF | SF | OF | DF;

#[inline]
fn parity(v: u64) -> u64 {
    if (v as u8).count_ones() % 2 == 0 { PF } else { 0 }
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
pub struct Gprs {
    pub rax: u64, pub rcx: u64, pub rdx: u64, pub rbx: u64,
    pub rsp: u64, pub rbp: u64, pub rsi: u64, pub rdi: u64,
    pub r8: u64, pub r9: u64, pub r10: u64, pub r11: u64,
    pub r12: u64, pub r13: u64, pub r14: u64, pub r15: u64,
}

#[repr(C, align(16))]
#[derive(Clone, Copy)]
pub struct Xmm(pub [u64; 2]);
impl Default for Xmm { fn default() -> Self { Xmm([0, 0]) } }

#[repr(C)]
pub struct GowCpu {
    pub gpr: Gprs,
    pub xmm: [Xmm; 17],  // XMM0..15 plus index 16 as a scratch

    pub rip: u64,
    pub flags: u64,
    pub mxcsr: u32,
    /// Next function RVA selected by the last control-flow helper. u32::MAX = stop.
    pub next_rva: u32,
    pub heap_base: u64,
    pub heap_size: u64,
    pub image_base: u64,
    pub image_size: u64,
    pub image: *mut u8,
    /// Legacy field (C ABI): kept for layout compatibility. The backing
    /// allocation now lives in the process-global shared-image registry (D015),
    /// so this Vec stays empty.
    pub image_buf: Vec<u8>,
    /// Owns the guest stack allocation.
    pub stack_buf: Vec<u8>,
    pub func_map: HashMap<u32, GowFunc>,
    pub teb: u64,
    /// Owns the TEB/PEB backing memory (valid for the CPU lifetime).
    pub teb_buf: Vec<u8>,
    pub call_depth: u32,
    pub missing_indirect_calls: u64,
    pub unimpl_hits: u64,
    pub unimpl_seen: std::collections::HashSet<u32>,
    /// Win32 import dispatch: IAT RVA -> host handler id.
    pub import_map: HashMap<u32, u32>,
    /// x87 FPU state (Rust-side; after the C-visible prefix on purpose).
    pub fpu: crate::x87::Fpu,
    /// Ring buffer of recent call target RVAs (diagnostics only).
    pub call_trace: [u32; 32],
    pub call_trace_pos: u32,
}

unsafe impl Send for GowCpu {}

pub const STOP_RVA: u32 = u32::MAX;

#[inline]
pub fn LANES32(v: [u64; 2]) -> [u32; 4] {
    [v[0] as u32, (v[0] >> 32) as u32, v[1] as u32, (v[1] >> 32) as u32]
}

/// Allocate a zeroed, process-lifetime block (leaked on purpose) for guest
/// structures like per-module TLS blocks.
fn alloc_guest_block(size: usize) -> *mut u8 {
    let layout = match std::alloc::Layout::from_size_align(size.max(0x1000), 0x1000) {
        Ok(l) => l,
        Err(_) => return std::ptr::null_mut(),
    };
    unsafe { std::alloc::alloc_zeroed(layout) }
}

/// Write `s` as UTF-16 (plus NUL) at `base + *off` inside a TEB/PEB scratch
/// area; returns (pointer, Length in bytes, MaximumLength in bytes) for an
/// RTL_USER_PROCESS_PARAMETERS UNICODE_STRING. Advances `*off`.
fn put_wide(base: u64, off: &mut usize, s: &str) -> (u64, u16, u16) {
    let p = base + *off as u64;
    let mut n = 0u16;
    unsafe {
        for ch in s.encode_utf16() {
            *((p + n as u64 * 2) as *mut u16) = ch;
            n += 1;
        }
        *((p + n as u64 * 2) as *mut u16) = 0;
    }
    *off += (n as usize + 1) * 2;
    (p, n * 2, (n + 1) * 2)
}

/// Map `size` bytes at the fixed address `base` (MAP_FIXED). Returns
/// (pointer, owned Vec, whether mapping succeeded). On failure, falls back to a
/// normal Vec so the program still runs (with a logged warning).
fn map_at(base: u64, size: usize) -> (*mut u8, Vec<u8>, bool) {
    #[cfg(unix)]
    unsafe {
        extern "C" {
            fn mmap(addr: *mut u8, len: usize, prot: i32, flags: i32, fd: i32, off: i64) -> *mut u8;
        }
        const PROT_READ: i32 = 1;
        const PROT_WRITE: i32 = 2;
        const PROT_EXEC: i32 = 4;
        const MAP_PRIVATE: i32 = 2;
        const MAP_ANONYMOUS: i32 = 0x20; // Linux
        const MAP_FIXED: i32 = 0x10;
        let p = mmap(
            base as *mut u8,
            size,
            PROT_READ | PROT_WRITE | PROT_EXEC,
            MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED,
            -1,
            0,
        );
        // MAP_FAILED is (void*)-1. On success the mapping lives for the process
        // lifetime (we never munmap); return an empty Vec so nothing tries to
        // free it.
        if p as isize != -1 {
            return (p, Vec::new(), true);
        }
    }
    let mut v = vec![0u8; size];
    let p = v.as_mut_ptr();
    (p, v, false)
}

// ---------------------------------------------------------------------------
// Shared guest-image mapping (D015)
// ---------------------------------------------------------------------------

/// Process-global registry of guest image mappings, keyed by base address.
///
/// Every `GowCpu::new` used to MAP_FIXED its own copy of the guest image at
/// the same base (0x140000000). The first `CreateThread` spawns a fresh GowCpu
/// for the new thread and the kernel silently REPLACED the mapping the main
/// thread was executing from — zeroed code, instant corruption. The first
/// mapping for a base now wins and is shared by every later CPU (thread
/// spawns, activity re-runs).
struct SharedImage {
    ptr: *mut u8,
    size: usize,
    /// Empty when MAP_FIXED succeeded (the mapping owns the memory).
    _buf: Vec<u8>,
}
unsafe impl Send for SharedImage {}

fn shared_images() -> &'static Mutex<HashMap<u64, SharedImage>> {
    static M: OnceLock<Mutex<HashMap<u64, SharedImage>>> = OnceLock::new();
    M.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Process-global TLS template (StartAddressOfRawData, size), set once by the PE
/// loader. GowCpu::new copies it into module 0's TLS slot for each new thread,
/// matching what the Windows loader does. See the TLS-slot setup in `new`.
fn tls_template_slot() -> &'static Mutex<Option<(u64, u32)>> {
    static S: OnceLock<Mutex<Option<(u64, u32)>>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(None))
}
pub fn set_tls_template(va: u64, size: u32) {
    *tls_template_slot().lock().unwrap() = Some((va, size));
}

/// Guest TLS callback VAs from the PE, registered by the loader paths.
/// Windows runs them with THREAD_ATTACH (2) on every new thread and
/// THREAD_DETACH (3) at thread exit — the CRT/engine register per-thread
/// state (allocator pool) there. Running them only on the main thread left
/// every worker with a null pool.
fn tls_callbacks_slot() -> &'static Mutex<Vec<u64>> {
    static S: OnceLock<Mutex<Vec<u64>>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(Vec::new()))
}
pub fn set_tls_callbacks(cbs: &[u64]) {
    *tls_callbacks_slot().lock().unwrap() = cbs.to_vec();
}
pub unsafe fn run_tls_callbacks(cpu: *mut GowCpu, reason: u64) {
    let cbs = tls_callbacks_slot().lock().unwrap().clone();
    let image_base = (*cpu).image_base;
    for cb in cbs {
        let rva = cb.wrapping_sub(image_base);
        if rva < 0xffff_ffff {
            crate::glog!("[gow.tls] thread callback rva=0x{rva:x} reason={reason}");
            (*cpu).gpr.rcx = image_base;
            (*cpu).gpr.rdx = reason;
            (*cpu).gpr.r8 = 0;
            gow_run(cpu, rva as u32);
        }
    }
}
fn tls_template() -> Option<(u64, u32)> {
    *tls_template_slot().lock().unwrap()
}

/// Copy the module TLS template into the given CPU's module-0 TLS slot. Used by
/// the JNI loader to patch the MAIN cpu, which is created before the PE (and
/// hence the template) is loaded. Thread spawns do this inside GowCpu::new.
pub unsafe fn refresh_tls_template(cpu: *mut GowCpu) {
    let Some((tva, tsize)) = tls_template() else { return; };
    if tsize == 0 { return; }
    let c = &*cpu;
    if c.teb == 0 { return; }
    let tls_ptr = *((c.teb + 0x58) as *const u64);
    crate::glog!("[gow.teb] refresh teb=0x{:x} [0x58]=0x{tls_ptr:x}", c.teb);
    if tls_ptr == 0 { return; }
    let slot0 = *(tls_ptr as *const u64);
    if slot0 == 0 { return; }
    let n = (tsize as usize).min(0x10000);
    std::ptr::copy_nonoverlapping(tva as *const u8, slot0 as *mut u8, n);
}

/// Map (or reuse) the guest image at `base`. Returns (pointer, mapped_at_fixed).
fn map_at_shared(base: u64, size: usize) -> (*mut u8, bool) {
    let mut map = shared_images().lock().unwrap();
    if let Some(img) = map.get(&base) {
        if img.size < size {
            crate::glog!(
                "[gow] WARNING: shared image at 0x{base:x} is 0x{:x} bytes but 0x{size:x} requested; reusing",
                img.size
            );
        }
        return (img.ptr, true);
    }
    let (p, buf, fixed) = map_at(base, size);
    let mapped = buf.len().max(size);
    map.insert(base, SharedImage { ptr: p, size: mapped, _buf: buf });
    (p, fixed)
}

/// Distinct missed indirect-call targets (dedup for the MISSCALL log).
fn misscall_seen() -> &'static Mutex<std::collections::HashSet<u64>> {
    static S: OnceLock<Mutex<std::collections::HashSet<u64>>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(std::collections::HashSet::new()))
}

/// Returns true the FIRST time a given (rva, addr) memory fault is seen, false
/// afterwards. Keeps the diagnostic log bounded when a corrupted guest loops on
/// the same wild address (build #167: 277k identical badloads → 455 MB log,
/// which buried the real 0xC0000409 root cause and filled device storage).
pub fn memfault_seen(rva: u64, addr: u64) -> bool {
    static S: OnceLock<Mutex<std::collections::HashMap<u64, u32>>> = OnceLock::new();
    let seen = S.get_or_init(|| Mutex::new(std::collections::HashMap::new()));
    let mut g = match seen.lock() { Ok(g) => g, Err(p) => p.into_inner() };
    // Cap per RVA, not per address: a free-list walk faults on thousands of
    // distinct addresses from one instruction, and logging each stalled boot.
    if g.len() >= 4096 && !g.contains_key(&rva) { return false; }
    let n = g.entry(rva).or_insert(0);
    *n += 1;
    let _ = addr;
    *n <= 8
}

/// True the FIRST time a given RVA is dispatched with no lifted entry. Dedups
/// the otherwise-silent gap so the log names the exact function that is missing.
pub fn missing_entry_seen(rva: u32) -> bool {
    static S: OnceLock<Mutex<std::collections::HashSet<u32>>> = OnceLock::new();
    let seen = S.get_or_init(|| Mutex::new(std::collections::HashSet::new()));
    let mut g = match seen.lock() { Ok(g) => g, Err(p) => p.into_inner() };
    if g.len() >= 512 { return false; }
    g.insert(rva)
}

/// True the FIRST time each distinct host-call target is seen (dedup): logs the
/// exact DXVK method RVA and its result so a failing COM call is visible.
pub fn com_trace_seen(target: u64) -> bool {
    static S: OnceLock<Mutex<std::collections::HashSet<u64>>> = OnceLock::new();
    let seen = S.get_or_init(|| Mutex::new(std::collections::HashSet::new()));
    let mut g = match seen.lock() { Ok(g) => g, Err(p) => p.into_inner() };
    if g.len() >= 256 { return false; }
    g.insert(target)
}

/// GOW_COM_TRACE line with the vtable slot and MS-x64 args, so a frame's
/// binds are identifiable (OMSetRenderTargets vs PSSetShaderResources vs
/// Draw) instead of an opaque host address. Slot is found by scanning
/// `this`'s vtable for the called target; args are rdx/r8/r9 plus the
/// first two stack args, captured BEFORE the call by the caller.
pub unsafe fn com_trace_log(cpu: *mut GowCpu, target_va: u64, this: u64, args: [u64; 7], r: u64) {
    let c = &*cpu;
    let mut slot: i64 = -1;
    if plausible_read(this, 8) {
        let vt = *(this as *const u64);
        if plausible_read(vt, 8 * 160) {
            for i in 0..160 {
                if *((vt + (i as u64) * 8) as *const u64) == target_va { slot = i; break; }
            }
        }
    }
    crate::glog!("[gow.com] host-call @{target_va:#x} this={this:#x} slot={slot} a1={:#x} a2={:#x} a3={:#x} a4={:#x} a5={:#x} a6={:#x} a7={:#x} -> rax={r:#x} from rva={:#x}",
        args[0], args[1], args[2], args[3], args[4], args[5], args[6],
        c.rip.wrapping_sub(c.image_base));
}

/// Stack offset of MS-x64 argument `n` (n >= 4, 0-based: arg4 is the 5th
/// argument) from the callee rsp. The lifter pushes the return address
/// before gow_call_ptr (recompiler lift.rs Call), so callee rsp points at
/// the return address, shadow space is [rsp+8..rsp+0x28], and the 5th
/// argument is at [rsp+0x28] — same layout arg() uses in d3d11_objects.
pub fn com_stack_arg_offset(n: u64) -> u64 {
    0x28 + (n - 4) * 8
}

/// Capture MS-x64 args (rdx, r8, r9, then stack args) pre-call.
pub unsafe fn com_args(cpu: *mut GowCpu) -> [u64; 7] {
    let c = &*cpu;
    let stack = |n: u64| {
        let a = c.gpr.rsp.wrapping_add(com_stack_arg_offset(n));
        if plausible_read(a, 8) { *(a as *const u64) } else { 0 }
    };
    [c.gpr.rdx, c.gpr.r8, c.gpr.r9, stack(4), stack(5), stack(6), stack(7)]
}

/// Function table emitted by the recompiler (gow_game.c) is registered at
/// startup via `install_registry`, so no extern symbol is required here.

#[repr(C)]
pub struct GowFuncEntry { pub rva: u32, pub fnptr: Option<GowFunc> }

/// Host-side boot used by tools/host_boot.c: runs the REAL game through the
/// runtime on the host with no APK/device. The C harness passes the generated
/// `gow_func_table` (terminated by fnptr==NULL) so this works even though the
/// table lives in the recompiled shards, not the runtime.
#[cfg(feature = "hostboot")]
pub unsafe fn host_boot_with_table(game_dir: &str, table: *const GowFuncEntry) -> i32 {
    // Build the registry from the C table.
    let mut entries: Vec<(u32, GowFunc)> = Vec::new();
    let mut p = table;
    while !p.is_null() {
        let e = &*p;
        match e.fnptr {
            Some(f) => entries.push((e.rva, f)),
            None => break,
        }
        p = p.add(1);
    }
    crate::glog!("[host] registry: {} functions", entries.len());
    install_registry(entries);
    eprintln!("[host] after registry install");

    // Opt-in crash diagnostics on the host (the device build disables it because
    // ART wraps sigaction). GOW_CRASHLOG=1 installs the SIGSEGV logger so a host
    // crash points at the exact guest RVA.
    if std::env::var_os("GOW_CRASHLOG").is_some() {
        crate::crashlog::install();
        crate::glog!("[host] crashlog installed");
    }

    // Enable file logging so the full boot trace is readable (the host runner
    // has no logcat). Writes gow-<pid>.log under the Port dir when present.
    let logdir = if std::path::Path::new(&format!("{game_dir}/Port")).exists() {
        format!("{game_dir}/Port")
    } else {
        game_dir.to_string()
    };
    crate::log::set_file_logging(true, &logdir);
    eprintln!("[host] file logging enabled in {logdir}");

    // PE metadata for the real game (fixed from the .exe header).
    let image_base = 0x140000000u64;
    let image_size = 0x519f000u64;
    let entry_rva = 0x3ec680u32;

    // Wire the import resolver + file table to the game dir.
    let mut res = crate::win32::ImportResolver::new(game_dir);
    let manifest_paths = [format!("{game_dir}/manifest.json")];
    if let Some(j) = manifest_paths.iter().find_map(|p| std::fs::read_to_string(p).ok()) {
        if res.load_manifest(&j).is_ok() {
            crate::glog!("[host] import resolver installed ({} slots)", res.slot_count());
        }
    } else {
        crate::glog!("[host] WARNING: no manifest.json in {game_dir}");
    }
    set_import_resolver(std::sync::Arc::new(res));

    // Host DXVK. The APK ships Android-WSI libraries, which cannot present to
    // X11, so the host uses a DXVK Native build with the SDL2 WSI
    // (tools/build_dxvk_host.sh). Load it before the guest runs so
    // D3D11CreateDevice/CreateDXGIFactory1 resolve instead of hitting the
    // "unresolved gfx import" path. GOW_GFX_BACKEND=native skips this.
    if !crate::vk_native::bridge::is_enabled() {
        let dir = std::env::var("GOW_DXVK_DIR")
            .unwrap_or_else(|_| format!("{game_dir}/dxvk-host"));
        if std::path::Path::new(&format!("{dir}/libdxvk_dxgi.so")).exists() {
            let g = crate::graphics::GraphicsBridge::new();
            if g.autoload(&dir) {
                crate::glog!("[host] DXVK host backend (SDL2 WSI) loaded from {dir}");
                // DXVK's SDL2 WSI queries Vulkan extensions inside
                // CreateDXGIFactory1 (before any window exists), so SDL video
                // must be initialised first or SDL_Vulkan_GetInstanceExtensions
                // dereferences an uninitialised driver and segfaults.
                if crate::sdl2win::ensure_video() {
                    crate::glog!("[host] SDL2 video initialised for DXVK WSI");
                } else {
                    crate::glog!("[host] WARNING: SDL2 video unavailable; DXVK WSI may crash");
                }
            } else {
                crate::glog!("[host] DXVK host backend failed to load from {dir}");
            }
        } else {
            crate::glog!("[host] no host DXVK in {dir} (set GOW_DXVK_DIR); D3D imports unresolved");
        }
    }

    // Bring up the graphics backend so the game's D3D11 calls are handled. On
    // the host the DXVK .so are not in an APK; GOW_GFX_BACKEND=native selects the
    // built-in renderer (no DXVK needed), which is how the host loop drives the
    // real game into its render path.
    if crate::vk_native::bridge::is_enabled() {
        crate::glog!("[host] GOW_GFX_BACKEND=native: creating native backend");
        if !crate::vk_native::bridge::create() {
            crate::glog!("[host] native backend creation failed (continuing)");
        }
    }

    let mut cpu = GowCpu::new(image_base, image_size as usize);
    let exe = format!("{game_dir}/GodOfWar/GoW.exe");
    let exe = if std::path::Path::new(&exe).exists() { exe } else { format!("{game_dir}/GoW.exe") };
    let pe = crate::pe_load::load_into(&exe, cpu.image, cpu.image_size as usize);
    crate::glog!("[host] PE loaded={}", pe.is_some());
    if let Some(info) = &pe {
        refresh_tls_template(cpu.as_mut() as *mut GowCpu);
        set_tls_callbacks(&info.tls_callbacks);
        for cb in &info.tls_callbacks {
            let rva = cb.wrapping_sub(image_base);
            if rva < 0xffff_ffff {
                for reason in [1u64, 2u64] {
                    crate::glog!("[host.tls] callback rva=0x{rva:x} reason={reason}");
                    let c = cpu.as_mut() as *mut GowCpu;
                    (*c).gpr.rcx = image_base;
                    (*c).gpr.rdx = reason;
                    (*c).gpr.r8 = 0;
                    gow_run(c, rva as u32);
                }
            }
        }
    }
    crate::glog!("[host] entry=0x{entry_rva:x} running");
    gow_run(cpu.as_mut() as *mut GowCpu, entry_rva);
    crate::glog!("[host] returned from entry");
    0
}

impl GowCpu {
    pub fn new(image_base: u64, image_size: usize) -> Box<Self> {
        // Map the guest image at its ORIGINAL virtual address (e.g. 0x140000000)
        // so guest pointers equal host pointers and absolute addresses in the
        // recompiled code (globals, vtables) are valid. The mapping is shared
        // process-wide per base (D015): a second GowCpu (thread spawn, activity
        // re-run) must never MAP_FIXED over live code.
        let (image, fixed) = map_at_shared(image_base, image_size);
        let mut stack = vec![0u8; 16 * 1024 * 1024];
        // Leave headroom above the initial RSP: at a real process entry, [rsp]
        // holds a return address and callers' frames live at higher addresses.
        // Starting exactly at the buffer end makes writes like [rsp+8] fault.
        let rsp = unsafe { stack.as_mut_ptr().add(stack.len() - 0x8000) as u64 };
        // Allocate a real TEB/PEB/TLS block so gs:/fs: accesses land on valid
        // memory. Windows x64 TEB layout used here (corrected, build #155
        // post-mortem: the PEB used to live at +0x30 and +0x60 stayed zero, so
        // every `gs:[0x60]` PEB walk dereferenced NULL — the [0x40]/[0x60]/
        // [0x80] small-offset badload family):
        //   0x08/0x10 -> NtTib.StackBase/StackLimit
        //   0x30 -> NtTib.Self (the TEB itself)
        //   0x38 -> EnvironmentPointer
        //   0x40/0x48 -> ClientId (process/thread id)
        //   0x58 -> ThreadLocalStoragePointer (array of TLS slot values)
        //   0x60 -> ProcessEnvironmentBlock
        //   0x148.. -> TlsSlots[64] (inline TLS storage, internal layout)
        let mut teb_buf = vec![0u8; 0x14000];
        let teb = teb_buf.as_mut_ptr() as u64;
        let peb = teb + 0x8000;
        let tls_ptr = teb + 0xC000; // TLS pointer array (distinct from PEB at +0x8000)
        unsafe {
            let stack_lo = stack.as_ptr() as u64;
            let stack_hi = stack_lo + stack.len() as u64;
            *((teb + 0x08) as *mut u64) = stack_hi;              // NtTib.StackBase
            *((teb + 0x10) as *mut u64) = stack_lo;              // NtTib.StackLimit
            *((teb + 0x30) as *mut u64) = teb;                   // NtTib.Self
            let env_block = teb + 0x1400;                        // empty env block (L"\0\0")
            *((teb + 0x38) as *mut u64) = env_block;             // EnvironmentPointer
            *((teb + 0x40) as *mut u64) = std::process::id() as u64; // ClientId.ProcessId
            *((teb + 0x48) as *mut u64) = crate::win32::tid();   // ClientId.ThreadId
            *((teb + 0x60) as *mut u64) = peb;                   // ProcessEnvironmentBlock
            // 128 TLS slots. Each slot must point at a REAL per-module TLS block
            // (Windows' loader allocates one per module index). A null slot makes
            // code like `mov rax,[gs:0x58]; mov rdx,[rax]; mov [rdx+0x80],..` fault.
            std::ptr::write_bytes(tls_ptr as *mut u8, 0, 0x800);
            for i in 0..128u64 {
                // Module 0 (the game image) needs a big TLS block: the image
                // template alone is 0x11f0 and the CRT keeps a growable array
                // past it (`[tls + 0xf8 + idx*8]`); the engine's GPU/VRAM probe
                // overflowed 64 KiB. The other 127 slots belong to modules we
                // never actually load (the CRT/D3D DLLs are emulated), so a
                // 64 KiB block is plenty and keeps the per-CPU footprint at
                // ~9 MiB instead of 128 MiB (7 CPUs used to exhaust the heap).
                let blk_size = if i == 0 { 0x100000usize } else { 0x10000usize };
                let blk = alloc_guest_block(blk_size);
                if !blk.is_null() {
                    std::ptr::write_bytes(blk, 0, blk_size);
                    *((tls_ptr + i * 8) as *mut u64) = blk as u64;
                }
            }
            // Slot 0 (module 0's TLS block) is mandatory: every gs:[0x58] TLS
            // access dereferences it. If the big block could not be allocated
            // (memory pressure), retry with progressively smaller sizes rather
            // than leaving a NULL slot that breaks the CRT/engine allocator.
            if *((tls_ptr) as *const u64) == 0 {
                for sz in [0x100000usize, 0x40000, 0x10000, 0x4000] {
                    let blk = alloc_guest_block(sz);
                    if !blk.is_null() {
                        *((tls_ptr) as *mut u64) = blk as u64;
                        crate::glog!("[gow.teb] WARN slot0 fell back to {sz} bytes");
                        break;
                    }
                }
            }
            *((teb + 0x58) as *mut u64) = tls_ptr;               // ThreadLocalStoragePointer
            crate::glog!("[gow.teb] new teb=0x{teb:x} tls_ptr=0x{tls_ptr:x} [0x58]=0x{:x} slot0=0x{:x}",
                *((teb + 0x58) as *const u64), *(tls_ptr as *const u64));
            // Module 0's TLS block (slot 0) must contain a COPY of the image's
            // TLS template: Windows' loader memcpys [StartAddressOfRawData,
            // EndAddressOfRawData) into every thread's TLS block at thread start.
            // Without it, `mov rax,[gs:0x58]; mov rdx,[rax]; mov rax,[rdx+0x28]`
            // reads 0 and the engine dereferences NULL (device log: the store at
            // 0x400cbb wrote to rcx=0). load_into() records the template VA/size.
            if let Some((tva, tsize)) = tls_template() {
                let slot0 = *((tls_ptr) as *const u64);
                if slot0 != 0 && tsize > 0 {
                    let n = (tsize as usize).min(0x10000);
                    std::ptr::copy_nonoverlapping(tva as *const u8, slot0 as *mut u8, n);
                }
            }
            // Inline TlsSlots array at 0x148 (already zeroed).

            // --- PEB ---
            *((peb + 0x10) as *mut u64) = image_base;            // ImageBaseAddress
            *((peb + 0x18) as *mut u64) = peb + 0x100;           // Ldr
            *((peb + 0x20) as *mut u64) = teb + 0x1000;          // ProcessParameters
            *((peb + 0x30) as *mut u64) = 0xdead_0001;           // ProcessHeap (matches GetProcessHeap)
            // PEB_LDR_DATA at peb+0x100 with self-linked empty list heads:
            // module enumeration finds zero modules instead of faulting on NULL.
            let ldr = peb + 0x100;
            *(ldr as *mut u32) = 0x30;                           // Length
            *((ldr + 0x04) as *mut u32) = 1;                     // Initialized
            for off in [0x10u64, 0x20, 0x30] {
                *((ldr + off) as *mut u64) = ldr + off;          // Flink = self
                *((ldr + off + 8) as *mut u64) = ldr + off;      // Blink = self
            }
            // --- RTL_USER_PROCESS_PARAMETERS at teb+0x1000 ---
            // x64 offsets: +0x00 MaximumLength/Length, +0x08 Flags,
            // +0x20/+0x28/+0x30 Standard handles, +0x38 CURDIR
            // (UNICODE_STRING + Handle), +0x50 DllPath, +0x60 ImagePathName,
            // +0x70 CommandLine, +0x80 Environment. A NULL ProcessParameters
            // left CRT/engine walkers dereferencing NULL+small.
            let pp = teb + 0x1000;
            let strs = teb + 0x1100;
            let mut so = 0usize;
            let (cd_ptr, cd_len, cd_max) = put_wide(strs, &mut so, "C:\\");
            let (dll_ptr, _, _) = put_wide(strs, &mut so, "");
            let (img_ptr, img_len, img_max) = put_wide(strs, &mut so, "C:\\GoW.exe");
            let (cmd_ptr, cmd_len, cmd_max) = put_wide(strs, &mut so, "GoW.exe");
            *((pp + 0x00) as *mut u32) = 0x90;                   // MaximumLength
            *((pp + 0x04) as *mut u32) = 0x90;                   // Length
            *((pp + 0x08) as *mut u32) = 0;                      // Flags
            *((pp + 0x20) as *mut u64) = 0xffff_fff4;            // StandardInput
            *((pp + 0x28) as *mut u64) = 0xffff_fff5;            // StandardOutput
            *((pp + 0x30) as *mut u64) = 0xffff_fff6;            // StandardError
            *((pp + 0x38) as *mut u16) = cd_len;                 // CurrentDirectory.DosPath.Length
            *((pp + 0x3a) as *mut u16) = cd_max;                 // .MaximumLength
            *((pp + 0x40) as *mut u64) = cd_ptr;                 // .Buffer
            *((pp + 0x48) as *mut u64) = 0;                      // .Handle
            *((pp + 0x50) as *mut u16) = 0;                      // DllPath.Length
            *((pp + 0x52) as *mut u16) = 2;                      // .MaximumLength
            *((pp + 0x58) as *mut u64) = dll_ptr;                // .Buffer (empty)
            *((pp + 0x60) as *mut u16) = img_len;                // ImagePathName.Length
            *((pp + 0x62) as *mut u16) = img_max;                // .MaximumLength
            *((pp + 0x68) as *mut u64) = img_ptr;                // .Buffer
            *((pp + 0x70) as *mut u16) = cmd_len;                // CommandLine.Length
            *((pp + 0x72) as *mut u16) = cmd_max;                // .MaximumLength
            *((pp + 0x78) as *mut u64) = cmd_ptr;                // .Buffer
            *((pp + 0x80) as *mut u64) = env_block;              // Environment (empty)
            // The env block itself: a double NUL terminator.
            *(env_block as *mut u16) = 0;
            *((env_block + 2) as *mut u16) = 0;
        }
        if !fixed {
            crate::glog!("[gow] WARNING: could not map image at 0x{image_base:x}; absolute addresses may fault");
        }
        Box::new(GowCpu {
            gpr: Gprs { rsp, ..Default::default() },
            xmm: [Xmm::default(); 17],
            fpu: crate::x87::Fpu::default(),
            call_trace: [0; 32],
            call_trace_pos: 0,
            rip: 0,
            flags: 0,
            mxcsr: 0x1f80,
            next_rva: STOP_RVA,
            heap_base: 0x1_0000_0000,
            heap_size: 0,
            image_base,
            image_size: image_size as u64,
            image,
            image_buf: Vec::new(), // owned by the shared-image registry (D015)
            stack_buf: stack,
            func_map: HashMap::new(),
            teb,
            teb_buf,
            call_depth: 0,
            missing_indirect_calls: 0,
            unimpl_hits: 0,
            unimpl_seen: std::collections::HashSet::new(),
            import_map: HashMap::new(),
        })
    }

    /// Copy the mapped image into the guest buffer at the guest image base offset.
    pub fn load_image(&mut self, mapped: &[u8]) {
        let n = mapped.len().min(self.image_size as usize);
        unsafe { std::ptr::copy_nonoverlapping(mapped.as_ptr(), self.image, n); }
    }

    #[inline]
    pub fn host_ptr(&self, guest_va: u64) -> *mut u8 {
        let off = guest_va.wrapping_sub(self.image_base);
        unsafe { self.image.add(off as usize) }
    }
}

/// Registry populated by generated code at init.
static REGISTRY: OnceLock<Vec<(u32, GowFunc)>> = OnceLock::new();

pub fn install_registry(entries: Vec<(u32, GowFunc)>) {
    let _ = REGISTRY.set(entries);
}
pub fn registry() -> &'static [(u32, GowFunc)] {
    REGISTRY.get().map(|v| v.as_slice()).unwrap_or(&[])
}

// ---------------------------------------------------------------------------
// Integer op helpers (exact flags for add/sub/logic; caller uses result)
// ---------------------------------------------------------------------------

#[no_mangle]
pub unsafe extern "C" fn gow_add64(cpu: *mut GowCpu, a: u64, b: u64, size_bits: u32) -> u64 {
    let bits = size_bits.clamp(8, 64);
    let mask = if bits == 64 { u64::MAX } else { (1u64 << bits) - 1 };
    // CF from unsigned overflow at operand width (old full>mask never
    // fired at 64 bits and inverted for sign-extended negative imm).
    let (am, bm) = (a & mask, b & mask);
    let r = am.wrapping_add(bm) & mask;
    let msb = 1u64 << (bits - 1);
    let mut f = 0u64;
    if (am as u128) + (bm as u128) > mask as u128 { f |= CF; }
    if (am ^ bm ^ r) & 0x10 != 0 { f |= AF; }
    if r == 0 { f |= ZF; }
    if r & msb != 0 { f |= SF; }
    f |= parity(r);
    if ((!(am ^ bm)) & (am ^ r)) & msb != 0 { f |= OF; }
    let c = &mut *cpu;
    c.flags = (c.flags & !(FLAG_MASK & !DF)) | (f & FLAG_MASK & !DF);
    r
}

/// INC/DEC: like add/sub 1 but CF is preserved.
#[no_mangle]
pub unsafe extern "C" fn gow_incdec64(cpu: *mut GowCpu, a: u64, size_bits: u32, dec: u32) -> u64 {
    let cf = (*cpu).flags & CF;
    let r = if dec != 0 { gow_sub64(cpu, a, 1, size_bits) } else { gow_add64(cpu, a, 1, size_bits) };
    (*cpu).flags = ((*cpu).flags & !CF) | cf;
    r
}

#[no_mangle]
pub unsafe extern "C" fn gow_sub64(cpu: *mut GowCpu, a: u64, b: u64, size_bits: u32) -> u64 {
    let bits = size_bits.clamp(8, 64);
    let mask = if bits == 64 { u64::MAX } else { (1u64 << bits) - 1 };
    let r = a.wrapping_sub(b) & mask;
    let msb = 1u64 << (bits - 1);
    let mut f = 0u64;
    if (a & mask) < (b & mask) { f |= CF; }
    if ((a ^ b ^ r) & 0x10) != 0 { f |= AF; }
    if r == 0 { f |= ZF; }
    if r & msb != 0 { f |= SF; }
    f |= parity(r);
    if ((a ^ b) & (a ^ r)) & msb != 0 { f |= OF; }
    let c = &mut *cpu;
    c.flags = (c.flags & !(FLAG_MASK & !DF)) | (f & FLAG_MASK & !DF);
    r
}

#[no_mangle]
pub unsafe extern "C" fn gow_logic64(cpu: *mut GowCpu, r: u64, size_bits: u32) -> u64 {
    let bits = size_bits.clamp(8, 64);
    let mask = if bits == 64 { u64::MAX } else { (1u64 << bits) - 1 };
    let r = r & mask;
    let msb = 1u64 << (bits - 1);
    let mut f = 0u64;
    if r == 0 { f |= ZF; }
    if r & msb != 0 { f |= SF; }
    f |= parity(r);
    let c = &mut *cpu;
    c.flags = (c.flags & !(FLAG_MASK & !DF)) | (f & FLAG_MASK & !DF);
    r
}

/// Condition codes matching x86 Jcc encoding (see header comment).
#[no_mangle]
pub unsafe extern "C" fn gow_test_cc(cpu: *mut GowCpu, cc: u32) -> u64 {
    let f = (*cpu).flags;
    let (cf, pf, zf, sf, of) = (
        f & CF != 0, f & PF != 0, f & ZF != 0, f & SF != 0, f & OF != 0,
    );
    let r = match cc {
        0x0 => of,                                 // O
        0x1 => !of,                               // NO
        0x2 => cf,                                // B / C
        0x3 => !cf,                               // AE / NC
        0x4 => zf,                                // E / Z
        0x5 => !zf,                               // NE / NZ
        0x6 => cf || zf,                          // BE
        0x7 => !cf && !zf,                        // A
        0x8 => sf,                                // S
        0x9 => !sf,                               // NS
        0xa => pf,                                // P
        0xb => !pf,                               // NP
        0xc => sf != of,                          // L
        0xd => sf == of,                          // GE
        0xe => zf || (sf != of),                  // LE
        0xf => !zf && (sf == of),                 // G
        _ => false,
    };
    if r { 1 } else { 0 }
}

// ---------------------------------------------------------------------------
// Memory (little-endian, unaligned-safe)
// ---------------------------------------------------------------------------

#[no_mangle]
pub unsafe extern "C" fn gow_load(cpu: *mut GowCpu, addr: u64, size: u32) -> u64 {
    {
        let t = (*cpu).teb;
        if t != 0 && addr >= t + 0x50 && addr < t + 0x68 {
            static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            if N.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 24 {
                let val = if size == 8 { *(addr as *const u64) } else { 0 };
                let slot0 = if val != 0 { *(val as *const u64) } else { 0 };
                crate::glog!("[gow.tebtrace] load addr=0x{addr:x} val=0x{val:x} slot0=0x{slot0:x} teb=0x{t:x} rsp=0x{:x} rva=0x{:x}", (*cpu).gpr.rsp, (*cpu).rip.wrapping_sub((*cpu).image_base));
            }
        }
    }
    if !plausible_read(addr, size as u64) {
        // Mirror gow_store: back a page that belongs to (or sits just past) one
        // of our reserves, then read it, so the engine's pool walk does not abort.
        if crate::win32::try_back_page(addr) {
            let p = addr as *const u8;
            return match size {
                1 => *p as u64,
                2 => (p as *const u16).read_unaligned() as u64,
                4 => (p as *const u32).read_unaligned() as u64,
                8 => (p as *const u64).read_unaligned(),
                _ => 0,
            };
        }
        let c = &*cpu;
        let rva = c.rip.wrapping_sub(c.image_base);
        // Dedup by (rva, addr): a hot loop hitting the same wild address must
        // not write hundreds of thousands of identical lines (the 455 MB log).
        if memfault_seen(rva, addr) {
            crate::glog!("[gow.badload] load addr=0x{addr:x} size={size} rva=0x{rva:x} rsp=0x{:x} rbp=0x{:x} rcx=0x{:x} rax=0x{:x}",
                c.gpr.rsp, c.gpr.rbp, c.gpr.rcx, c.gpr.rax);
        }
        return 0;
    }
    let p = addr as *const u8;
    match size {
        1 => *p as u64,
        2 => (p as *const u16).read_unaligned() as u64,
        4 => (p as *const u32).read_unaligned() as u64,
        8 => (p as *const u64).read_unaligned(),
        _ => 0,
    }
}

pub static STACKWATCH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
#[no_mangle]
pub unsafe extern "C" fn gow_store(cpu: *mut GowCpu, addr: u64, v: u64, size: u32) {
    {
        let w = STACKWATCH.load(std::sync::atomic::Ordering::Relaxed);
        let rip_rva = (*cpu).rip.wrapping_sub((*cpu).image_base);
        if w != 0 && (*cpu).gpr.rsp < w.wrapping_sub(0x278) && addr >= w.wrapping_sub(0x40) && addr < w && size >= 4
            && !(0x4f1e90..0x4f2600).contains(&rip_rva)
            && plausible_mem(addr, 8) {
            static WN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            if WN.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 40 {
                let c = &*cpu;
                crate::glog!("[gow.stackwatch] store v=0x{v:x} addr=0x{addr:x} (entry-0x{:x}) size={size} rip_rva=0x{:x} trace={}",
                    w - addr, c.rip.wrapping_sub(c.image_base), format_trace(c));
            }
        }
    }
    if addr == 0x14242e268 && std::env::var_os("GOW_SPAWNTRACE").is_some() {
        let c = &*cpu;
        crate::glog!("[gow.watch] store [0x14242e268]=0x{v:x} size={size} rip_rva=0x{:x} trace={}",
            c.rip.wrapping_sub(c.image_base), format_trace(c));
    }
    {
        let t = (*cpu).teb;
        if t != 0 && addr >= t + 0x50 && addr < t + 0x68 {
            static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            if N.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 24 {
                crate::glog!("[gow.tebtrace] store addr=0x{addr:x} v=0x{v:x} teb=0x{t:x} rva=0x{:x}", (*cpu).rip.wrapping_sub((*cpu).image_base));
            }
        }
    }
    if !plausible_mem(addr, size as u64) {
        // The page may be inside an engine pool that spans a range we reserved
        // but never touched, or just past it (the engine's VRAM manager sizes a
        // free-list from a running counter and walks a few MiB past the block).
        // Windows would have that VA mapped (a reserve is valid to commit); map
        // it lazily here so the write lands instead of aborting the boot.
        if crate::win32::try_back_page(addr) {
            let p = addr as *mut u8;
            match size {
                1 => *p = v as u8,
                2 => (p as *mut u16).write_unaligned(v as u16),
                4 => (p as *mut u32).write_unaligned(v as u32),
                8 => (p as *mut u64).write_unaligned(v),
                _ => {}
            }
            return;
        }
        let c = &*cpu;
        let rva = c.rip.wrapping_sub(c.image_base);
        if memfault_seen(rva, addr) {
            crate::glog!("[gow.badstore] store addr=0x{addr:x} size={size} rva=0x{rva:x} rsp=0x{:x} rbp=0x{:x} rdi=0x{:x} rsi=0x{:x} rcx=0x{:x} rax=0x{:x}",
                c.gpr.rsp, c.gpr.rbp, c.gpr.rdi, c.gpr.rsi, c.gpr.rcx, c.gpr.rax);
            crate::glog!("[gow.trace] recent calls: {}", format_trace(c));
            // Full register dump for the free-list builder (f_40a610): r13/r14/r15
            // are the pool base/limit/stride, so the origin of a wild write is visible.
            crate::glog!("[gow.badstore] regs r8=0x{:x} r9=0x{:x} r10=0x{:x} r11=0x{:x} r12=0x{:x} r13=0x{:x} r14=0x{:x} r15=0x{:x} rbx=0x{:x}",
                c.gpr.r8, c.gpr.r9, c.gpr.r10, c.gpr.r11, c.gpr.r12, c.gpr.r13, c.gpr.r14, c.gpr.r15, c.gpr.rbx);
            crate::win32::log_big_ranges();
        }
        return;
    }
    let p = addr as *mut u8;
    match size {
        1 => *p = v as u8,
        2 => (p as *mut u16).write_unaligned(v as u16),
        4 => (p as *mut u32).write_unaligned(v as u32),
        8 => (p as *mut u64).write_unaligned(v),
        _ => {}
    }
}


/// Atomic RMW helpers for lock cmpxchg/xchg/xadd. The lifted code used
/// separate load+store with flag computation in between; a racing thread
/// could store in that window and the first thread then overwrote it --
/// the Async FileIO completion (xchg [node]=0) was resurrected to 3 by
/// the main thread's poll (lock cmpxchg), hanging the boot forever.
#[no_mangle]
pub unsafe extern "C" fn gow_cmpxchg(cpu: *mut GowCpu, addr: u64, expected: u64, new: u64, size: u32) -> u64 {
    if !plausible_mem(addr, size as u64) { return gow_load(cpu, addr, size); }
    use std::sync::atomic::Ordering::SeqCst;
    match size {
        1 => (* (addr as *const std::sync::atomic::AtomicU8)).compare_exchange(expected as u8, new as u8, SeqCst, SeqCst).unwrap_or_else(|e| e) as u64,
        2 => (* (addr as *const std::sync::atomic::AtomicU16)).compare_exchange(expected as u16, new as u16, SeqCst, SeqCst).unwrap_or_else(|e| e) as u64,
        4 => (* (addr as *const std::sync::atomic::AtomicU32)).compare_exchange(expected as u32, new as u32, SeqCst, SeqCst).unwrap_or_else(|e| e) as u64,
        _ => (* (addr as *const std::sync::atomic::AtomicU64)).compare_exchange(expected, new, SeqCst, SeqCst).unwrap_or_else(|e| e),
    }
}
#[no_mangle]
pub unsafe extern "C" fn gow_xchg(cpu: *mut GowCpu, addr: u64, val: u64, size: u32) -> u64 {
    if !plausible_mem(addr, size as u64) { let o = gow_load(cpu, addr, size); gow_store(cpu, addr, val, size); return o; }
    use std::sync::atomic::Ordering::SeqCst;
    match size {
        1 => (* (addr as *const std::sync::atomic::AtomicU8)).swap(val as u8, SeqCst) as u64,
        2 => (* (addr as *const std::sync::atomic::AtomicU16)).swap(val as u16, SeqCst) as u64,
        4 => (* (addr as *const std::sync::atomic::AtomicU32)).swap(val as u32, SeqCst) as u64,
        _ => (* (addr as *const std::sync::atomic::AtomicU64)).swap(val, SeqCst),
    }
}
#[no_mangle]
pub unsafe extern "C" fn gow_xadd(cpu: *mut GowCpu, addr: u64, val: u64, size: u32) -> u64 {
    if !plausible_mem(addr, size as u64) { let o = gow_load(cpu, addr, size); gow_store(cpu, addr, o.wrapping_add(val), size); return o; }
    use std::sync::atomic::Ordering::SeqCst;
    match size {
        1 => (* (addr as *const std::sync::atomic::AtomicU8)).fetch_add(val as u8, SeqCst) as u64,
        2 => (* (addr as *const std::sync::atomic::AtomicU16)).fetch_add(val as u16, SeqCst) as u64,
        4 => (* (addr as *const std::sync::atomic::AtomicU32)).fetch_add(val as u32, SeqCst) as u64,
        _ => (* (addr as *const std::sync::atomic::AtomicU64)).fetch_add(val, SeqCst),
    }
}

/// Atomic lock-prefixed RMW (add/sub/and/or/xor/inc/dec) and bit ops.
/// Lifted as separate load/store, `lock bts` spinlock acquire could leak
/// the lock under contention: B loads 1, A releases (store 0), B stores
/// 1 with CF=1 and spins forever on a lock nobody owns (run 235 job
/// outstanding). fetch_* SeqCst + flags from the old value.
#[no_mangle]
pub unsafe extern "C" fn gow_lock_rmw(cpu: *mut GowCpu, addr: u64, val: u64, size: u32, op: u32) -> u64 {
    use std::sync::atomic::Ordering::SeqCst;
    if !plausible_mem(addr, size as u64) {
        let o = gow_load(cpu, addr, size);
        let r = match op { 0 => o.wrapping_add(val), 1 => o.wrapping_sub(val), 2 => o & val, 3 => o | val, 4 => o ^ val, 5 => o.wrapping_add(1), _ => o.wrapping_sub(1) };
        gow_store(cpu, addr, r, size);
        return o;
    }
    macro_rules! rmw {
        ($t:ty) => {{
            let a = &*(addr as *const $t);
            (match op {
                0 => a.fetch_add(val as _, SeqCst),
                1 => a.fetch_sub(val as _, SeqCst),
                2 => a.fetch_and(val as _, SeqCst),
                3 => a.fetch_or(val as _, SeqCst),
                4 => a.fetch_xor(val as _, SeqCst),
                5 => a.fetch_add(1, SeqCst),
                _ => a.fetch_sub(1, SeqCst),
            }) as u64
        }};
    }
    let old = match size {
        1 => rmw!(std::sync::atomic::AtomicU8),
        2 => rmw!(std::sync::atomic::AtomicU16),
        4 => rmw!(std::sync::atomic::AtomicU32),
        _ => rmw!(std::sync::atomic::AtomicU64),
    };
    let bits = size * 8;
    match op {
        0 => { gow_add64(cpu, old, val, bits); }
        1 => { gow_sub64(cpu, old, val, bits); }
        2 => { gow_logic64(cpu, old & val, bits); }
        3 => { gow_logic64(cpu, old | val, bits); }
        4 => { gow_logic64(cpu, old ^ val, bits); }
        5 => { gow_incdec64(cpu, old, bits, 0); }
        _ => { gow_incdec64(cpu, old, bits, 1); }
    }
    old
}

#[no_mangle]
pub unsafe extern "C" fn gow_bt_mem(cpu: *mut GowCpu, addr: u64, i: u64, size: u32, op: u32) -> u64 {
    use std::sync::atomic::Ordering::SeqCst;
    let bit = 1u64 << (i % 64);
    if !plausible_mem(addr, size as u64) {
        let o = gow_load(cpu, addr, size);
        return gow_bt(cpu, o, i, size * 8, op);
    }
    let old = match size {
        1 => { let a = &*(addr as *const std::sync::atomic::AtomicU8); (match op { 1 => a.fetch_or(bit as u8, SeqCst), 2 => a.fetch_and(!(bit as u8), SeqCst), 3 => a.fetch_xor(bit as u8, SeqCst), _ => a.load(SeqCst) }) as u64 }
        2 => { let a = &*(addr as *const std::sync::atomic::AtomicU16); (match op { 1 => a.fetch_or(bit as u16, SeqCst), 2 => a.fetch_and(!(bit as u16), SeqCst), 3 => a.fetch_xor(bit as u16, SeqCst), _ => a.load(SeqCst) }) as u64 }
        4 => { let a = &*(addr as *const std::sync::atomic::AtomicU32); (match op { 1 => a.fetch_or(bit as u32, SeqCst), 2 => a.fetch_and(!(bit as u32), SeqCst), 3 => a.fetch_xor(bit as u32, SeqCst), _ => a.load(SeqCst) }) as u64 }
        _ => { let a = &*(addr as *const std::sync::atomic::AtomicU64); match op { 1 => a.fetch_or(bit, SeqCst), 2 => a.fetch_and(!bit, SeqCst), 3 => a.fetch_xor(bit, SeqCst), _ => a.load(SeqCst) } }
    };
    let c = &mut *cpu;
    c.flags = (c.flags & !CF) | (if old & bit != 0 { CF } else { 0 });
    old
}

#[no_mangle]
pub unsafe extern "C" fn gow_load128(cpu: *mut GowCpu, addr: u64, out: *mut u8) {
    // Same policy as gow_load: a wild address is logged and answered with
    // zeros instead of faulting the host. 128-bit loads were the last
    // unvalidated guest-memory path (build #155: `movdqu xmm,[x]` with a
    // corrupted base was a hard SIGSEGV inside the runtime).
    if !plausible_read(addr, 16) {
        let c = &*cpu;
        crate::glog!("[gow.badload] load128 addr=0x{addr:x} rva=0x{:x} rsp=0x{:x} rcx=0x{:x} rax=0x{:x}",
            c.rip.wrapping_sub(c.image_base), c.gpr.rsp, c.gpr.rcx, c.gpr.rax);
        std::ptr::write_bytes(out, 0, 16);
        return;
    }
    std::ptr::copy_nonoverlapping(addr as *const u8, out, 16);
}
#[no_mangle]
pub unsafe extern "C" fn gow_store128(cpu: *mut GowCpu, addr: u64, v: *const u8) {
    if !plausible_mem(addr, 16) {
        let c = &*cpu;
        crate::glog!("[gow.badstore] store128 addr=0x{addr:x} rva=0x{:x} rsp=0x{:x} rcx=0x{:x} rax=0x{:x}",
            c.rip.wrapping_sub(c.image_base), c.gpr.rsp, c.gpr.rcx, c.gpr.rax);
        return;
    }
    std::ptr::copy_nonoverlapping(v, addr as *mut u8, 16);
}


/// Real memory width of the SSE move at c.rip. The lifter emits the same
/// 16-byte gow_load/store_xmm for packed moves AND scalar movss/movsd;
/// a 16-byte movss store stomps the neighbouring field/GS cookie (proven:
/// f_44d040 cookie overwritten by xmm high lanes). Decode the opcode at
/// rip (generated code sets rip before each instruction): F3 0F 10/11 =
/// movss (4), F2 0F 10/11 = movsd (8), else packed (16).
unsafe fn xmm_mem_width(c: &GowCpu) -> u64 {
    if c.rip < c.image_base || c.rip + 4 > c.image_base + c.image_size {
        return 16;
    }
    let b = std::slice::from_raw_parts(c.rip as *const u8, 4);
    let (mut i, mut pfx) = (0usize, 0u8);
    loop {
        match b[i] {
            0x66 | 0xf2 | 0xf3 => { pfx = b[i]; i += 1; }
            0x40..=0x4f => i += 1,
            _ => break,
        }
        if i > 2 { return 16; }
    }
    if b[i] == 0x0f && (b[i + 1] == 0x10 || b[i + 1] == 0x11) {
        match pfx { 0xf3 => 4, 0xf2 => 8, _ => 16 }
    } else {
        16
    }
}

#[no_mangle]
pub unsafe extern "C" fn gow_load_xmm(cpu: *mut GowCpu, reg: u32, addr: u64) {
    let c = &mut *cpu;
    if !plausible_mem(addr, 16) {
        // Rate-limit per RVA: an uncapped loop here wrote 388MB of log and
        // filled /tmp (run72 abort).
        if memfault_seen(c.rip.wrapping_sub(c.image_base), addr) {
            crate::glog!("[gow.badload] load_xmm reg={reg} addr=0x{addr:x} rva=0x{:x} rsp=0x{:x} rcx=0x{:x} rax=0x{:x}",
                c.rip.wrapping_sub(c.image_base), c.gpr.rsp, c.gpr.rcx, c.gpr.rax);
        }
        c.xmm[reg as usize] = Xmm([0, 0]);
        return;
    }
    match xmm_mem_width(c) {
        // Scalar load: low lane only, rest zeroed (real movss/movsd).
        4 => c.xmm[reg as usize] = Xmm([(addr as *const u32).read_unaligned() as u64, 0]),
        8 => c.xmm[reg as usize] = Xmm([(addr as *const u64).read_unaligned(), 0]),
        _ => {
            c.xmm[reg as usize].0[0] = (addr as *const u64).read_unaligned();
            c.xmm[reg as usize].0[1] = (addr as *const u64).add(1).read_unaligned();
        }
    }
}
#[no_mangle]
pub unsafe extern "C" fn gow_store_xmm(cpu: *mut GowCpu, reg: u32, addr: u64) {
    let c = &*cpu;
    // Validate the target: a wild address (not in any mapped region) means the
    // guest computed a bad pointer. Log the exact guest RVA and register state
    // instead of faulting, so the bug is visible.
    if !plausible_mem(addr, 16) {
        if memfault_seen(c.rip.wrapping_sub(c.image_base), addr) {
            crate::glog!(
                "[gow.badstore] store_xmm reg={reg} addr=0x{addr:x} rva=0x{:x} rsp=0x{:x} rbp=0x{:x} rdi=0x{:x} rsi=0x{:x} rbx=0x{:x} rcx=0x{:x}",
                c.rip.wrapping_sub(c.image_base), c.gpr.rsp, c.gpr.rbp, c.gpr.rdi, c.gpr.rsi, c.gpr.rbx, c.gpr.rcx
            );
        }
        return;
    }
    match xmm_mem_width(c) {
        4 => (addr as *mut u32).write_unaligned(c.xmm[reg as usize].0[0] as u32),
        8 => (addr as *mut u64).write_unaligned(c.xmm[reg as usize].0[0]),
        _ => {
            (addr as *mut u64).write_unaligned(c.xmm[reg as usize].0[0]);
            (addr as *mut u64).add(1).write_unaligned(c.xmm[reg as usize].0[1]);
        }
    }
}

/// Very loose check that an address range is plausibly writable: it must be in
/// the guest image, the guest heap/stack, or low user space — not a wild value
/// like 0xffffffff... or a small offset.
#[inline]
pub fn plausible_mem(addr: u64, len: u64) -> bool {
    if addr < 0x10000 { return false; }
    if addr.checked_add(len).is_none() { return false; }
    // Hostcall thunk pseudo-addresses (hostcall::THUNK_BASE = 0x0000_0a00_
    // 0000_0000, one entry per 0x10): they are CALLABLE but no memory is
    // mapped there. Since CreateFiber hands them out as handles (D019), a
    // guest that reads through one (treating the handle as a struct pointer)
    // would fault the host — answer 0 / log instead. 0x10000 covers 4096
    // thunks; beyond that the range stays open (calls still dispatch through
    // the hostcall table).
    if (0x0000_0a00_0000_0000..0x0000_0a00_0001_0000).contains(&addr) { return false; }
    // Reject the wild/negative canonical range: top 16 bits all ones
    // (0xffff_xxxx...) is the kernel/-1 range.
    let top = addr >> 48;
    if top == 0xffff { return false; }
    // The remaining tags are all *plausible* in principle, but the guest can
    // still compute a pointer that lands in an UNMAPPED hole (a heap overrun,
    // an MTE tag mismatch, an off-by-N). `str`/`ldr` there faults the host and
    // kills the run. Back the page lazily when it belongs to one of our reserves,
    // then verify with /proc/self/maps so the fault becomes a logged
    // badload/badstore and the engine keeps running — the same policy as the
    // other validators. `try_back_page` is safe to call first: it refuses to
    // remap a page the kernel already maps (mincore), so it can only back a
    // genuinely absent page.
    if crate::win32::try_back_page(addr) {
        return true;
    }
    is_mapped(addr, len, true)
}

/// Readable variant: a COM vtable in a backend .so lives in `.data.rel.ro`
/// (`r--`), which the writable-only check rejected — the guest read
/// `[vtable+0]` as 0, MISSCALLed QueryInterface, and (when the vtable
/// address's low32 was positive) looped forever enumerating adapters from
/// a null factory. Loads only need readability.
pub fn plausible_read(addr: u64, len: u64) -> bool {
    if addr < 0x10000 { return false; }
    if addr.checked_add(len).is_none() { return false; }
    if (0x0000_0a00_0000_0000..0x0000_0a00_0001_0000).contains(&addr) { return false; }
    if addr >> 48 == 0xffff { return false; }
    if crate::win32::try_back_page(addr) {
        return true;
    }
    is_mapped(addr, len, false)
}

/// Cached table of writable/readable mappings from /proc/self/maps, with the
/// top-byte address tag stripped (Android TBI/MTE: the guest holds
/// `0xb400_007cfa7c3400` while the kernel maps `0x0000_7cfa7c3400`). A page can
/// be mapped but PROT_NONE (a guard page), which mincore reports as present but
/// a `str` there still faults — so permission matters, not just presence.
fn is_mapped(addr: u64, len: u64, write: bool) -> bool {
    // Trust any address inside a block WE allocated (the arena, a VirtualAlloc,
    // a guest TLS/heap block): those are mapped by construction, and
    // /proc/self/maps on Android/MTE splits them with PROT_NONE guard granule
    // pages that a kernel-level check would miss-report.
    if crate::win32::addr_in_tracked_block(addr, len) {
        return true;
    }
    // Strip the top-byte tag for comparisons against /proc/self/maps.
    let untag = |a: u64| a & 0x00ff_ffff_ffff_ffff;
    let a = untag(addr);
    let b = untag(addr.wrapping_add(len.max(1)));
    // A stale cache hit is dangerous: the region may have been unmapped
    // since (thread exit frees its stack) and the store then segfaults
    // the host (WideCharToMultiByte after Present). Refresh first when
    // the cache is older than the refresh throttle.
    refresh_maps(false);
    let contains = |g: &Vec<(u64, u64, bool)>| {
        g.iter().any(|&(lo, hi, w)| a >= lo && b <= hi && (!write || w))
    };
    {
        let g = mapped_regions().lock().unwrap_or_else(|e| e.into_inner());
        if contains(&g) {
            return true;
        }
    }
    // Miss: the cache may predate a heap growth (D3D11CreateDevice allocates
    // the device/context/swapchain objects, then the guest immediately
    // calls through them). Force one refresh past the throttle before
    // declaring the address unmapped.
    refresh_maps(true);
    let g = mapped_regions().lock().unwrap_or_else(|e| e.into_inner());
    let hit = g.iter().find(|&&(lo, hi, w)| a >= lo && b <= hi && (!write || w)).copied();
    if std::env::var_os("GOW_MEMTRACE").is_some() {
        match hit {
            Some((lo, hi, _)) => crate::glog!("[gow.memtrace] mapped addr=0x{addr:x} real=0x{a:x} in [0x{lo:x},0x{hi:x})"),
            None => crate::glog!("[gow.memtrace] unmapped addr=0x{addr:x} (real 0x{a:x}) len={len} regions={}", g.len()),
        }
    }
    hit.is_some()
}

/// Reload the writable-region cache from /proc/self/maps (rate-limited: only a
/// genuine miss triggers it, and at most every 200 ms, so the heap growing at
/// boot is picked up without a parse per access).
fn refresh_maps(force: bool) {
    use std::sync::atomic::{AtomicU64, Ordering};
    static LAST: AtomicU64 = AtomicU64::new(0);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    // Forced refreshes (on a miss) get a much shorter throttle so a
    // badload loop cannot turn into a /proc parse storm.
    let throttle = if force { 20 } else { 200 };
    if now.saturating_sub(LAST.load(Ordering::Relaxed)) < throttle {
        return;
    }
    LAST.store(now, Ordering::Relaxed);
    let Ok(maps) = std::fs::read_to_string("/proc/self/maps") else { return };
    let mut regions: Vec<(u64, u64, bool)> = Vec::with_capacity(512);
    for line in maps.lines() {
        // "<start>-<end> <perms> <off> <dev> <inode> <path>"
        let mut it = line.split_whitespace();
        let (Some(range), Some(perms)) = (it.next(), it.next()) else { continue };
        // Cache readable regions with a writable flag: loads may read
        // .data.rel.ro vtables (r--), stores still require rw. A PROT_NONE
        // guard page (---p) is neither.
        if !perms.starts_with('r') {
            continue;
        }
        let writable = perms.starts_with("rw");
        let Some((lo, hi)) = range.split_once('-') else { continue };
        if let (Ok(lo), Ok(hi)) = (u64::from_str_radix(lo, 16), u64::from_str_radix(hi, 16)) {
            regions.push((lo, hi, writable));
        }
    }
    let g = mapped_regions();
    let mut g = g.lock().unwrap_or_else(|e| e.into_inner());
    *g = regions;
}

fn mapped_regions() -> &'static std::sync::Mutex<Vec<(u64, u64, bool)>> {
    static R: std::sync::OnceLock<std::sync::Mutex<Vec<(u64, u64, bool)>>> = std::sync::OnceLock::new();
    R.get_or_init(|| std::sync::Mutex::new(Vec::new()))
}

#[no_mangle]
pub unsafe extern "C" fn gow_pop64(cpu: *mut GowCpu) -> u64 {
    let c = &mut *cpu;
    if !plausible_mem(c.gpr.rsp, 8) {
        crate::glog!("[gow.badload] pop64 rsp=0x{:x} rva=0x{:x} (stack pointer wild; returning 0)",
            c.gpr.rsp, c.rip.wrapping_sub(c.image_base));
        return 0;
    }
    let v = (c.gpr.rsp as *const u64).read_unaligned();
    c.gpr.rsp += 8;
    v
}
#[no_mangle]
pub unsafe extern "C" fn gow_push64(cpu: *mut GowCpu, v: u64) {
    let c = &mut *cpu;
    if !plausible_mem(c.gpr.rsp.wrapping_sub(8), 8) {
        crate::glog!("[gow.badstore] push64 rsp=0x{:x} rva=0x{:x} (stack pointer wild; push skipped)",
            c.gpr.rsp, c.rip.wrapping_sub(c.image_base));
        return;
    }
    c.gpr.rsp -= 8;
    (c.gpr.rsp as *mut u64).write_unaligned(v);
}

// ---------------------------------------------------------------------------
// XMM minimal ops (used by lifted SSE)
// ---------------------------------------------------------------------------

#[no_mangle]
pub unsafe extern "C" fn gow_xmm_movaps(cpu: *mut GowCpu, dst: i32, src: i32) {
    let c = &mut *cpu;
    // Also serves movss/movsd reg-reg: merge only the low lane, preserve
    // the rest of dst (real scalar semantics).
    match xmm_mem_width(c) {
        4 => {
            let lo = c.xmm[src as usize].0[0] as u32 as u64;
            c.xmm[dst as usize].0[0] = (c.xmm[dst as usize].0[0] & !0xffff_ffff) | lo;
        }
        8 => c.xmm[dst as usize].0[0] = c.xmm[src as usize].0[0],
        _ => c.xmm[dst as usize] = c.xmm[src as usize],
    }
}
#[no_mangle]
pub unsafe extern "C" fn gow_xmm_pxor(cpu: *mut GowCpu, dst: i32, src: i32) {
    let c = &mut *cpu;
    c.xmm[dst as usize].0[0] ^= c.xmm[src as usize].0[0];
    c.xmm[dst as usize].0[1] ^= c.xmm[src as usize].0[1];
}
#[no_mangle]
pub unsafe extern "C" fn gow_xmm_pand(cpu: *mut GowCpu, dst: i32, src: i32) {
    let c = &mut *cpu;
    c.xmm[dst as usize].0[0] &= c.xmm[src as usize].0[0];
    c.xmm[dst as usize].0[1] &= c.xmm[src as usize].0[1];
}
#[no_mangle]
pub unsafe extern "C" fn gow_xmm_por(cpu: *mut GowCpu, dst: i32, src: i32) {
    let c = &mut *cpu;
    c.xmm[dst as usize].0[0] |= c.xmm[src as usize].0[0];
    c.xmm[dst as usize].0[1] |= c.xmm[src as usize].0[1];
}
#[no_mangle]
pub unsafe extern "C" fn gow_xmm_padd(cpu: *mut GowCpu, dst: i32, src: i32, size: u32) {
    let c = &mut *cpu;
    let b = c.xmm[src as usize].0;
    let a = &mut c.xmm[dst as usize].0;
    match size {
        1 => { let (x, y) = (a[0].to_le_bytes(), b[0].to_le_bytes()); let mut o = [0u8;8]; for i in 0..8 { o[i] = x[i].wrapping_add(y[i]); } a[0]=u64::from_le_bytes(o); let (x,y)=(a[1].to_le_bytes(),b[1].to_le_bytes()); let mut o=[0u8;8]; for i in 0..8{o[i]=x[i].wrapping_add(y[i]);} a[1]=u64::from_le_bytes(o); }
        2 => { let (x, y) = (a[0].to_le_bytes(), b[0].to_le_bytes()); let mut o = [0u8;8]; for i in 0..4 { let xi=u16::from_le_bytes([x[i*2],x[i*2+1]]); let yi=u16::from_le_bytes([y[i*2],y[i*2+1]]); o[i*2..i*2+2].copy_from_slice(&xi.wrapping_add(yi).to_le_bytes()); } a[0]=u64::from_le_bytes(o); let (x,y)=(a[1].to_le_bytes(),b[1].to_le_bytes()); let mut o=[0u8;8]; for i in 0..4{let xi=u16::from_le_bytes([x[i*2],x[i*2+1]]);let yi=u16::from_le_bytes([y[i*2],y[i*2+1]]);o[i*2..i*2+2].copy_from_slice(&xi.wrapping_add(yi).to_le_bytes());} a[1]=u64::from_le_bytes(o); }
        4 => { a[0] = (a[0] as u32).wrapping_add(b[0] as u32) as u64 | (( (a[0]>>32) as u32).wrapping_add((b[0]>>32) as u32) as u64) << 32; a[1] = (a[1] as u32).wrapping_add(b[1] as u32) as u64 | (( (a[1]>>32) as u32).wrapping_add((b[1]>>32) as u32) as u64) << 32; }
        8 => { a[0] = a[0].wrapping_add(b[0]); a[1] = a[1].wrapping_add(b[1]); }
        _ => {}
    }
}
#[no_mangle]
pub unsafe extern "C" fn gow_xmm_psub(cpu: *mut GowCpu, dst: i32, src: i32, size: u32) {
    let c = &mut *cpu;
    let b = c.xmm[src as usize].0;
    let a = &mut c.xmm[dst as usize].0;
    match size {
        1 | 2 => { for w in 0..2 { let (x, y) = (a[w].to_le_bytes(), b[w].to_le_bytes()); let mut o = [0u8;8];
            if size == 1 { for i in 0..8 { o[i] = x[i].wrapping_sub(y[i]); } }
            else { for i in 0..4 { let xi=u16::from_le_bytes([x[i*2],x[i*2+1]]); let yi=u16::from_le_bytes([y[i*2],y[i*2+1]]); o[i*2..i*2+2].copy_from_slice(&xi.wrapping_sub(yi).to_le_bytes()); } }
            a[w]=u64::from_le_bytes(o); } }
        4 => { a[0] = (a[0] as u32).wrapping_sub(b[0] as u32) as u64 | (((a[0]>>32) as u32).wrapping_sub((b[0]>>32) as u32) as u64) << 32; a[1] = (a[1] as u32).wrapping_sub(b[1] as u32) as u64 | (((a[1]>>32) as u32).wrapping_sub((b[1]>>32) as u32) as u64) << 32; }
        8 => { a[0] = a[0].wrapping_sub(b[0]); a[1] = a[1].wrapping_sub(b[1]); }
        _ => {}
    }
}
#[no_mangle]
pub unsafe extern "C" fn gow_xmm_pcmpeq(cpu: *mut GowCpu, dst: i32, src: i32, size: u32) {
    let c = &mut *cpu;
    let b = c.xmm[src as usize].0;
    let a = &mut c.xmm[dst as usize].0;
    match size {
        1 | 2 => { for w in 0..2 { let (x, y) = (a[w].to_le_bytes(), b[w].to_le_bytes()); let mut o = [0u8;8];
            if size == 1 { for i in 0..8 { o[i] = if x[i]==y[i] {0xff} else {0}; } }
            else { for i in 0..4 { let eq = x[i*2]==y[i*2] && x[i*2+1]==y[i*2+1]; o[i*2]=if eq {0xff} else {0}; o[i*2+1]=o[i*2]; } }
            a[w]=u64::from_le_bytes(o); } }
        4 => { let m0 = if (a[0] as u32)==(b[0] as u32) {0xffff_ffffu64} else {0}; let m1 = if ((a[0]>>32) as u32)==((b[0]>>32) as u32) {0xffff_ffffu64} else {0}; a[0]=m0|(m1<<32); let m0 = if (a[1] as u32)==(b[1] as u32) {0xffff_ffffu64} else {0}; let m1 = if ((a[1]>>32) as u32)==((b[1]>>32) as u32) {0xffff_ffffu64} else {0}; a[1]=m0|(m1<<32); }
        _ => {}
    }
}
#[no_mangle]
pub unsafe extern "C" fn gow_xmm_arith_ps(cpu: *mut GowCpu, dst: i32, src: i32, op: u32) {
    let c = &mut *cpu;
    let a = c.xmm[dst as usize].0;
    let b = c.xmm[src as usize].0;
    let mut o = [0f32; 4];
    for i in 0..4 {
        let x = f32::from_bits((a[i / 2] >> (32 * (i % 2))) as u32);
        let y = f32::from_bits((b[i / 2] >> (32 * (i % 2))) as u32);
        let r = match op { 0 => x + y, 1 => x - y, 2 => x * y, 3 => x / y, _ => x };
        o[i] = r;
    }
    c.xmm[dst as usize].0[0] = o[0].to_bits() as u64 | (o[1].to_bits() as u64) << 32;
    c.xmm[dst as usize].0[1] = o[2].to_bits() as u64 | (o[3].to_bits() as u64) << 32;
}
#[no_mangle]
pub unsafe extern "C" fn gow_xmm_arith_ss(cpu: *mut GowCpu, dst: i32, src: i32, op: u32) {
    let c = &mut *cpu;
    let a = c.xmm[dst as usize].0[0] as u32;
    let b = c.xmm[src as usize].0[0] as u32;
    let x = f32::from_bits(a);
    let y = f32::from_bits(b);
    let r = match op { 0 => x + y, 1 => x - y, 2 => x * y, 3 => x / y, _ => x };
    c.xmm[dst as usize].0[0] = (c.xmm[dst as usize].0[0] & 0xffff_ffff_0000_0000) | r.to_bits() as u64;
}

// ---------------------------------------------------------------------------
// Control flow
// ---------------------------------------------------------------------------

#[no_mangle]
pub unsafe extern "C" fn gow_call(cpu: *mut GowCpu, target_rva: u32, return_rva: u32) {
    let c = &mut *cpu;
    gow_push64(cpu, return_rva as u64);
    c.next_rva = target_rva;
}

#[no_mangle]
pub unsafe extern "C" fn gow_jump(cpu: *mut GowCpu, target_rva: u32) {
    (*cpu).next_rva = target_rva;
}

/// Fallback for a `call` whose target is in-image but is not a known function
/// entry (computed target, thunk, or code the discovery pass did not list).
/// Records the miss and returns; it never silently executes the wrong code.
#[no_mangle]
pub unsafe extern "C" fn gow_trampoline(cpu: *mut GowCpu, target_rva: u32) {
    let c = &mut *cpu;
    c.missing_indirect_calls += 1;
    if c.missing_indirect_calls <= 64 {
        crate::glog!("[gow] trampoline miss -> rva=0x{target_rva:x} (no lifted entry)");
    }
}

/// Decode a bare `jmp reg` stub (FF E0..E7, optionally REX.W prefixed) —
/// the CFG `__guard_dispatch_icall_fptr` stub is exactly `jmp *rax` at an
/// RVA with no .pdata entry, so it is never lifted. Every indirect call
/// routed through it (including the TLS-callback table walk that registers
/// the per-thread allocator pool) died as a trampoline/MISSCALL miss.
/// Returns the register index (x86 encoding order) to jump through.
fn jmp_reg_stub(bytes: &[u8]) -> Option<usize> {
    let b = match bytes {
        [0xff, m, ..] => *m,
        [0x48, 0xff, m, ..] => *m,
        _ => return None,
    };
    if (0xe0..=0xe7).contains(&b) { Some((b - 0xe0) as usize) } else { None }
}

fn gpr_by_index(c: &GowCpu, i: usize) -> u64 {
    match i {
        0 => c.gpr.rax, 1 => c.gpr.rcx, 2 => c.gpr.rdx, 3 => c.gpr.rbx,
        4 => c.gpr.rsp, 5 => c.gpr.rbp, 6 => c.gpr.rsi, _ => c.gpr.rdi,
    }
}

/// If `target_va` is an unlifted in-image `jmp reg` stub, resolve through
/// the register (bounded hops). Otherwise return the target unchanged.
unsafe fn resolve_jmp_stub(cpu: *mut GowCpu, mut target_va: u64) -> u64 {
    for _ in 0..4 {
        let c = &*cpu;
        if target_va < c.image_base || target_va >= c.image_base + c.image_size {
            break;
        }
        let rva = (target_va - c.image_base) as u32;
        if c.func_map.contains_key(&rva) { break; }
        if !plausible_mem(target_va, 3) { break; }
        let bytes = std::slice::from_raw_parts(target_va as *const u8, 3);
        match jmp_reg_stub(bytes) {
            Some(reg) => target_va = gpr_by_index(c, reg),
            None => break,
        }
    }
    target_va
}

/// Callee-saved guard (env GOW_CALLEE_GUARD): snapshot before an indirect
/// call, log divergence after. Spawn/activation loses r13/rbp somewhere.
unsafe fn callee_snapshot(cpu: *mut GowCpu) -> [u64; 9] {
    let c = &*cpu;
    [c.gpr.rbx, c.gpr.rbp, c.gpr.rsi, c.gpr.rdi, c.gpr.r12, c.gpr.r13, c.gpr.r14, c.gpr.r15, c.gpr.rsp]
}
#[no_mangle]
pub unsafe extern "C" fn gow_callee_save(cpu: *mut GowCpu, out: *mut u64) {
    let snap = callee_snapshot(cpu);
    for (i, v) in snap.iter().enumerate() { *out.add(i) = *v; }
}
#[no_mangle]
pub unsafe extern "C" fn gow_callee_check(cpu: *mut GowCpu, before: *const u64, target_rva: u32, caller_rva: u32) {
    let mut b = [0u64; 9];
    for i in 0..9 { b[i] = *before.add(i); }
    callee_check(cpu, b, target_rva as u64, caller_rva as u64);
}
unsafe fn callee_check(cpu: *mut GowCpu, before: [u64; 9], target: u64, caller_rva: u64) {
    if std::env::var_os("GOW_CALLEE_GUARD").is_none() { return; }
    let after = callee_snapshot(cpu);
    // Ignore rdi/rsp: mid-function jump-table targets legitimately move
    // them. rbx/rbp/rsi/r12-r15 must survive any call.
    let idx = [0usize, 1, 2, 4, 5, 6, 7];
    if caller_rva != 0x9ecccd && idx.iter().any(|&i| after[i] != before[i]) {
        static GN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        if GN.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 60 {
            crate::glog!("[gow.callee] target=0x{target:x} caller_rva=0x{caller_rva:x} before={before:x?} after={after:x?}");
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn gow_call_ptr(cpu: *mut GowCpu, target_va: u64) {
    let target_va = resolve_jmp_stub(cpu, target_va);
    if std::env::var_os("GOW_CALLEE_GUARD").is_some() {
        let caller = (*cpu).rip.wrapping_sub((*cpu).image_base);
        if (0x468880..0x468960).contains(&caller) || (0x4f1e90..0x4f2600).contains(&caller) {
            crate::glog!("[gow.callptr] caller_rva=0x{caller:x} target=0x{target_va:x} rcx=0x{:x} rdx=0x{:x}", (*cpu).gpr.rcx, (*cpu).gpr.rdx);
        }
    }
    // `call [reg/mem]` is an INDIRECT CALL: unlike `jmp`, control must come back
    // to the instruction after the call with the callee's result in RAX. The
    // recompiler's model is nested C calls (D008): a direct call pushes the
    // return RVA, runs `f_target(cpu)`, then pops. This function must do the
    // same for an indirect target, otherwise the target was merely *queued* in
    // `next_rva` and the caller kept executing past the call — clobbering the
    // very registers (e.g. `xor ecx,ecx` before `_endthreadex`) the callee
    // needed. That is what made the job workers call `[rbx+0x10]` out of order
    // and the scheduler see a zero job descriptor (D041).
    if crate::hostcall::is_thunk(target_va) {
        let before = callee_snapshot(cpu);
        let caller = (*cpu).rip.wrapping_sub((*cpu).image_base);
        crate::hostcall::call(target_va, cpu);
        callee_check(cpu, before, target_va, caller);
        return;
    }
    let c = &mut *cpu;
    if target_va >= c.image_base && target_va < c.image_base + c.image_size {
        let rva = (target_va - c.image_base) as u32;
        if let Some(f) = c.func_map.get(&rva).copied() {
            let before = callee_snapshot(cpu);
            let caller = c.rip.wrapping_sub(c.image_base);
            gow_trace_enter(cpu, rva);
            f(cpu); // run inline; the callee's `ret` is a C return
            callee_check(cpu, before, target_va, caller);
            return;
        }
        // In-image but not lifted: fall back to the deferred dispatch.
        c.next_rva = rva;
    } else if crate::hostcall::is_host_code(target_va) {
        let this = c.gpr.rcx;
        let args = com_args(cpu);
        let r = crate::graphics::GraphicsBridge::call_addr_raw(target_va as usize, cpu);
        if com_trace_seen(target_va) || std::env::var_os("GOW_COM_TRACE").is_some() {
            com_trace_log(cpu, target_va, this, args, r);
        }
        (*cpu).gpr.rax = r;
    } else {
        c.missing_indirect_calls += 1;
        let should_log = {
            let mut seen = misscall_seen().lock().unwrap();
            seen.len() < 256 && seen.insert(target_va ^ (c.rip.wrapping_sub(c.image_base) << 1))
        };
        if should_log {
            crate::glog!("[gow.MISSCALL] indirect target_va=0x{target_va:x} (rva would be 0x{:x}) from rva=0x{:x}",
                target_va.wrapping_sub(c.image_base),
                c.rip.wrapping_sub(c.image_base));
            if std::env::var_os("GOW_ASSETTRACE").is_some() {
                // Connect-phase vcalls (handler v28 at 0x4f0ed5, entity
                // v80/sub58 at 0x4f858c/0x4f85bb, broadcast 0x75cc8e):
                // log this/vtable so a dead handler is identifiable.
                let rd = |a: u64| -> u64 {
                    if plausible_mem(a, 8) { *(a as *const u64) } else { 0 }
                };
                crate::glog!("[gow.MISSCALL]   rcx=0x{:x} [rcx]=0x{:x} rdx=0x{:x} [rdx]=0x{:x} rax=0x{:x} trace={}",
                    c.gpr.rcx, rd(c.gpr.rcx), c.gpr.rdx, rd(c.gpr.rdx),
                    c.gpr.rax, format_trace(c));
                let tb = if plausible_mem(c.gpr.rdi + 8, 1) {
                    *((c.gpr.rdi + 8) as *const u8) as u64
                } else { 0 };
                let mut nn = String::new();
                for k in 0..256u64 {
                    if rd(c.image_base + 0x123b5d0 + k * 8) != 0 {
                        let h = rd(c.image_base + 0x123b5d0 + k * 8);
                        nn.push_str(&format!("{k:x}:h=0x{h:x},vt=0x{:x},v20=0x{:x},v28=0x{:x} ", rd(h), rd(rd(h)+0x20), rd(rd(h)+0x28)));
                    }
                }
                crate::glog!("[gow.MISSCALL]   rdi=0x{:x} [rdi]=0x{:x} byte[rdi+8]=0x{tb:x} handler=0x{:x} handlers_nonnull: {nn}",
                    c.gpr.rdi, rd(c.gpr.rdi),
                    rd(c.image_base + 0x123b5d0 + tb * 8));
            }
        }
        // A call through a null/dead vtable slot must not look like S_OK:
        // rax still held the vtable pointer (often 0), so the guest's
        // `test eax,eax; jns` took the success path and looped forever
        // enumerating adapters from a null factory (runs 159/160/162).
        // E_FAIL lets its own error handling run.
        c.gpr.rax = 0x8000_4005;
        c.next_rva = STOP_RVA;
    }
}

#[no_mangle]
pub unsafe extern "C" fn gow_call_indirect(cpu: *mut GowCpu, target_va: u64) {
    if std::env::var_os("GOW_CALLEE_GUARD").is_some() {
        static JN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let cr = (*cpu).rip.wrapping_sub((*cpu).image_base);
        if (0x54e9f0..0x54f000).contains(&cr) || (0x550ee0..0x551000).contains(&cr) && JN.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 80 {
            crate::glog!("[gow.jmpind] caller_rva=0x{:x} target=0x{target_va:x} rax=0x{:x} rcx=0x{:x}",
                (*cpu).rip.wrapping_sub((*cpu).image_base), (*cpu).gpr.rax, (*cpu).gpr.rcx);
        }
    }
    let target_va = resolve_jmp_stub(cpu, target_va);
    let _c = &mut *cpu;
    // Host thunk (COM method / host-provided function): run it directly.
    if crate::hostcall::is_thunk(target_va) {
        let before = callee_snapshot(cpu);
        let caller = (*cpu).rip.wrapping_sub((*cpu).image_base);
        crate::hostcall::call(target_va, cpu);
        callee_check(cpu, before, target_va, caller);
        return;
    }
    let c = &mut *cpu;
    if target_va >= c.image_base && target_va < c.image_base + c.image_size {
        let rva = (target_va - c.image_base) as u32;
        // Jump tables (`jmp rcx` into a case label inside the same function,
        // e.g. f_9a5840's bind-flag switch) must run inline: queueing the
        // target in next_rva and returning let the caller continue with
        // callee-saved registers clobbered (r14=0) and the epilogue skipped.
        if let Some(f) = c.func_map.get(&rva).copied() {
            let before = callee_snapshot(cpu);
            let caller = c.rip.wrapping_sub(c.image_base);
            gow_trace_enter(cpu, rva);
            f(cpu);
            callee_check(cpu, before, target_va, caller);
            return;
        }
        c.next_rva = rva;
    } else if crate::hostcall::is_host_code(target_va) {
        // A real host function pointer the guest obtained from a loaded backend
        // (e.g. DXVK returns an IDXGIFactory1 whose vtable methods live inside
        // libdxvk_dxgi.so). Marshal the guest's MS-x64 registers into the host
        // AArch64 call and put the result back in RAX. Without this, every COM
        // virtual call on a backend object (CreateSwapChain, GetAdapter,
        // CreateTexture2D, ...) was a MISSCALL and D3D never progressed.
        let this = c.gpr.rcx;
        let args = com_args(cpu);
        let r = crate::graphics::GraphicsBridge::call_addr_raw(target_va as usize, cpu);
        if com_trace_seen(target_va) || std::env::var_os("GOW_COM_TRACE").is_some() {
            com_trace_log(cpu, target_va, this, args, r);
        }
        (*cpu).gpr.rax = r;
    } else {
        c.missing_indirect_calls += 1;
        // Dedup: a retry loop hitting the same dead pointer must not flood the
        // log (the old per-occurrence cap produced megabytes per minute on a
        // hot error loop). Each distinct target logs once, capped at 64.
        let should_log = {
            let mut seen = misscall_seen().lock().unwrap();
            seen.len() < 256 && seen.insert(target_va ^ (c.rip.wrapping_sub(c.image_base) << 1))
        };
        if should_log {
            // Include the calling function's RVA: with the target address
            // alone you cannot tell WHICH null vtable/import slot was called.
            crate::glog!("[gow.MISSCALL] indirect target_va=0x{target_va:x} (rva would be 0x{:x}) from rva=0x{:x}",
                target_va.wrapping_sub(c.image_base),
                c.rip.wrapping_sub(c.image_base));
        }
        c.gpr.rax = 0x8000_4005; // E_FAIL, not S_OK (see above)
        c.next_rva = STOP_RVA;
    }
}

#[no_mangle]
pub unsafe extern "C" fn gow_ret(cpu: *mut GowCpu) {
    let c = &mut *cpu;
    let r = gow_pop64(cpu) as u32;
    // Sentinel pushed by gow_run when entering the outermost function ends the run.
    if r == STOP_RVA {
        c.next_rva = STOP_RVA;
        return;
    }
    c.next_rva = r;
}

#[no_mangle]
pub unsafe extern "C" fn gow_unimpl(cpu: *mut GowCpu, rva: u32, mnemonic: u32) {
    let c = &mut *cpu;
    c.unimpl_hits += 1;
    // Log each distinct missing RVA once (dedup), so the log lists the actual
    // coverage holes instead of repeating a hot loop thousands of times.
    if c.unimpl_seen.insert(rva) {
        crate::glog!("[gow.UNIMPL] rva=0x{rva:x} mnemonic={mnemonic}");
    }
}

/// Format the recent call ring (oldest first).
pub fn format_trace(c: &GowCpu) -> String {
    let n = (c.call_trace_pos & 31) as usize;
    let mut out = String::new();
    for k in 0..32 {
        let idx = (n + k) & 31;
        let v = c.call_trace[idx];
        if v != 0 {
            out.push_str(&format!("0x{v:x} "));
        }
    }
    out
}

#[no_mangle]
pub unsafe extern "C" fn gow_enter(cpu: *mut GowCpu, frame: u64, level: u64) {
    // x86 ENTER: push rbp; rbp = rsp; (optionally copy level-1 frames); rsp -= frame.
    let c = &mut *cpu;
    gow_push64(cpu, c.gpr.rbp);
    let sp = c.gpr.rsp;
    if level > 0 {
        for _ in 1..level {
            c.gpr.rbp = c.gpr.rbp.wrapping_sub(8);
            gow_push64(cpu, gow_load(cpu, c.gpr.rbp, 8));
        }
        gow_push64(cpu, sp);
    }
    c.gpr.rbp = sp;
    c.gpr.rsp = c.gpr.rsp.wrapping_sub(frame);
}

pub static LAST_JOB: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static LAST_JOB_FUNC: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static LAST_JOB_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static LAST_JOB_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static LAST_GROUP: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static LAST_GROUP_RA: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Scale a guest Lua GC wall-clock budget (microseconds). Capped at
/// 1s so a bad env value cannot wedge a frame forever.
pub fn lua_gc_budget_scaled(budget_us: u64, scale: u64) -> u64 {
    budget_us.saturating_mul(scale.max(1)).min(1_000_000)
}

fn lua_gc_budget_scale() -> u64 {
    static SCALE: OnceLock<u64> = OnceLock::new();
    *SCALE.get_or_init(|| {
        std::env::var("GOW_LUA_GC_BUDGET_SCALE")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .filter(|&v| v >= 1)
            .unwrap_or(1)
    })
}

/// Per-VM Lua allocator / GC counters for GOW_GCTRACE.
/// alloc[ud] = [calls, net_bytes, gross_new, gross_old]
/// gc[L]     = [budget_calls, luaC_steps, step_calls, budget_us_sum]
fn lua_gc_hook(c: &mut GowCpu, rva: u32) {
    static GC: OnceLock<Mutex<HashMap<u64, [i64; 4]>>> = OnceLock::new();
    let trace = std::env::var_os("GOW_GCTRACE").is_some();
    if rva == 0x5a6fc0 {
        let scale = lua_gc_budget_scale();
        if scale > 1 {
            c.gpr.r8 = lua_gc_budget_scaled(c.gpr.r8, scale);
        }
        if !trace { return; }
        let l = c.gpr.rdx;
        let (calls, steps, step_calls, budget_sum) = {
            let mut m = GC.get_or_init(|| Mutex::new(HashMap::new())).lock().unwrap();
            let e = m.entry(l).or_default();
            e[0] += 1;
            e[3] += c.gpr.r8 as i64;
            (e[0], e[1], e[2], e[3])
        };
        if calls <= 3 || calls % 300 == 0 {
            let rd = |a: u64| -> i64 {
                if plausible_mem(a, 8) { unsafe { *(a as *const i64) } } else { 0 }
            };
            let rb = |a: u64| -> u64 {
                if plausible_mem(a, 1) { unsafe { *(a as *const u8) as u64 } } else { 0 }
            };
            let g = rd(l + 0x18) as u64;
            crate::glog!("[gow.gc] L=0x{l:x} calls={calls} steps={steps} step_calls={step_calls} budget_us={} scale={scale} budget_sum={budget_sum} totalbytes={} gcdebt={} gcstate={} gckind={} gcrunning={}",
                c.gpr.r8, rd(g + 0x10), rd(g + 0x18),
                rb(g + 0x55), rb(g + 0x56), rb(g + 0x57));
        }
        return;
    }
    if !trace && rva != 0x5a6120 { return; }
    if rva == 0x9f3280 || rva == 0x5a6ed0 {
        let l = if rva == 0x9f3280 { c.gpr.rcx } else { c.gpr.rdx };
        let (steps, step_calls) = {
            let mut m = GC.get_or_init(|| Mutex::new(HashMap::new())).lock().unwrap();
            let e = m.entry(l).or_default();
            if rva == 0x9f3280 { e[1] += 1; } else { e[2] += 1; }
            (e[1], e[2])
        };
        if rva == 0x9f3280 && steps % 3000 == 0 {
            let rd = |a: u64| -> i64 {
                if plausible_mem(a, 8) { unsafe { *(a as *const i64) } } else { 0 }
            };
            let g = rd(l + 0x18) as u64;
            let rb = |a: u64| -> u64 {
                if plausible_mem(a, 1) { unsafe { *(a as *const u8) as u64 } } else { 0 }
            };
            crate::glog!("[gow.gc] step L=0x{l:x} steps={steps} step_calls={step_calls} totalbytes={} gcdebt={} gcstate={} gckind={} gcrunning={}",
                rd(g + 0x10), rd(g + 0x18), rb(g + 0x55), rb(g + 0x56), rb(g + 0x57));
        }
        return;
    }
    // rva == 0x5a6120: Lua allocator (ud, ptr, osize, nsize)
    static ALLOC: OnceLock<Mutex<HashMap<u64, [i64; 4]>>> = OnceLock::new();
    let ud = c.gpr.rcx;
    let (calls, net, gross_new, gross_old) = {
        let mut m = ALLOC.get_or_init(|| Mutex::new(HashMap::new())).lock().unwrap();
        let e = m.entry(ud).or_default();
        e[0] += 1;
        e[1] += c.gpr.r9 as i64 - c.gpr.r8 as i64;
        e[2] += c.gpr.r9 as i64;
        e[3] += c.gpr.r8 as i64;
        (e[0], e[1], e[2], e[3])
    };
    // VM identity: L=[ud+0x58], heap=[ud+0x68], heap_size=[heap+0x10],
    // name=[ud+0x38] (cstr in the OOM message). Engine creates VMs with
    // gcrunning=0 (f_5a69f0) expecting manual GC; the budgeted wrappers
    // f_5a6ed0/f_5a6fc0 have no callers in this build, so a VM whose
    // manual GC is never scheduled fills its heap. GOW_LUA_GCRUNNING=1
    // forces automatic GC on first alloc as a discriminating experiment.
    let rd = |a: u64| -> u64 {
        if plausible_mem(a, 8) { unsafe { *(a as *const u64) } } else { 0 }
    };
    let l = rd(ud + 0x58);
    let g = rd(l + 0x18);
    if calls == 1 {
        let name_ptr = rd(ud + 0x38);
        let mut name = String::new();
        let mut p = name_ptr;
        while plausible_mem(p, 1) && name.len() < 48 {
            let b = unsafe { *(p as *const u8) };
            if b == 0 { break; }
            name.push(b as char);
            p += 1;
        }
        let heap = rd(ud + 0x68);
        let heap_size = if plausible_mem(heap + 0x10, 4) {
            unsafe { *((heap + 0x10) as *const u32) }
        } else { 0 };
        let gcrunning = if plausible_mem(g + 0x57, 1) {
            unsafe { *((g + 0x57) as *const u8) }
        } else { 0 };
        if trace {
            crate::glog!("[gow.gc] vm ud=0x{ud:x} L=0x{l:x} name={name:?} heap=0x{heap:x} heap_size={heap_size} gcrunning={gcrunning}");
        }
    }
    // L is 0 on the first alloc (lua_newstate itself); force on every
    // alloc once L exists, in case the engine resets it to manual.
    // Default on (run 252: guest progressed past the burst, created
    // For100_River/golog/goboat/For075_Lighting VMs, draws doubled;
    // without it Lua OOM wedged progression). GOW_LUA_GCRUNNING=0 opts out.
    if std::env::var("GOW_LUA_GCRUNNING").map(|v| v != "0").unwrap_or(true)
        && l != 0 && plausible_mem(g + 0x57, 1)
        && unsafe { *((g + 0x57) as *const u8) } == 0
    {
        unsafe { *((g + 0x57) as *mut u8) = 1; }
        static FORCED: OnceLock<Mutex<std::collections::HashSet<u64>>> = OnceLock::new();
        if FORCED.get_or_init(|| Mutex::new(std::collections::HashSet::new()))
            .lock().unwrap().insert(ud)
        {
            crate::glog!("[gow.gc] forced gcrunning=1 ud=0x{ud:x} L=0x{l:x}");
        }
    }
    if trace && calls % 50_000 == 0 {
        let total = if plausible_mem(g + 0x10, 8) {
            unsafe { *((g + 0x10) as *const i64) }
        } else { 0 };
        let debt = if plausible_mem(g + 0x18, 8) {
            unsafe { *((g + 0x18) as *const i64) }
        } else { 0 };
        crate::glog!("[gow.gc] alloc ud=0x{ud:x} L=0x{l:x} calls={calls} net={net} gross_new={gross_new} gross_old={gross_old} totalbytes={total} gcdebt={debt}");
    }
}

#[no_mangle]
pub unsafe extern "C" fn gow_trace_enter(cpu: *mut GowCpu, rva: u32) {
    let c = &mut *cpu;
    let i = (c.call_trace_pos & 31) as usize;
    c.call_trace[i] = rva;
    c.call_trace_pos = c.call_trace_pos.wrapping_add(1);
    // Job lifecycle capture for the wait-help deadlock: remember the
    // last job executed (f_b33c60, rcx=job, func=[job], counter ptr at
    // job+0x50) and the last group waited on (f_b35180, rcx=group).
    // The JOBTRACE sampler prints both; when main spins with
    // outstanding=1, the last executed job is the one never completed.
    if rva == 0xb33c60 || rva == 0xb35180 {
        use std::sync::atomic::Ordering::Relaxed;
        if rva == 0xb33c60 {
            let job = c.gpr.rcx;
            let func = if plausible_mem(job, 8) { *(job as *const u64) & 0xffff_ffff_ffff } else { 0 };
            let counter = if plausible_mem(job + 0x50, 8) { *((job + 0x50) as *const u64) } else { 0 };
            LAST_JOB.store(job, Relaxed);
            LAST_JOB_FUNC.store(func, Relaxed);
            LAST_JOB_COUNTER.store(counter, Relaxed);
            LAST_JOB_SEQ.fetch_add(1, Relaxed);
        } else {
            LAST_GROUP.store(c.gpr.rcx, Relaxed);
            let ra = if plausible_mem(c.gpr.rsp, 8) { *(c.gpr.rsp as *const u64) } else { 0 };
            LAST_GROUP_RA.store(ra.wrapping_sub(c.image_base), Relaxed);
        }
    }
    // Audio DSP loop trace: f_c4f2d0 dispatch while desc frames > voice
    // pos; degenerate voice spins under allocator CS (run 241).
    if rva == 0xc4f2d0 {
        // Anti-deadlock: resampler step <= 0 (degenerate ratio/pitch)
        // produces 0 frames forever under the audio CS, wedging jobs.
        // Clamp to the game's own minimum sentinel magnitude.
        let state = c.gpr.rcx;
        if plausible_mem(state + 0x38, 4) {
            let step = *((state + 0x34) as *const i32);
            if step <= 0 {
                crate::glog!("[gow.dsp] clamp step {step} -> 1 state=0x{state:x} ratio_bits=0x{:x}",
                    *((state + 0x54) as *const u32));
                *((state + 0x34) as *mut i32) = 1;
                *((state + 0x38) as *mut i32) = 1;
            }
        }
    }
    if rva == 0xc4f2d0 || rva == 0xc60f40 {
        use std::sync::atomic::Ordering::Relaxed;
        static DSP_N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = DSP_N.fetch_add(1, Relaxed);
        if n < 20 || n % 100000 == 0 {
            let rd = |a: u64| -> u64 { if plausible_mem(a, 8) { *(a as *const u64) } else { 0 } };
            let rd4 = |a: u64| -> u64 { if plausible_mem(a, 4) { *(a as *const u32) as u64 } else { 0 } };
            let rd2 = |a: u64| -> u64 { if plausible_mem(a, 2) { *(a as *const u16) as u64 } else { 0 } };
            let (rcx, rdx, r8, r9) = (c.gpr.rcx, c.gpr.rdx, c.gpr.r8, c.gpr.r9);
            crate::glog!("[gow.dsp] n={n} rva=0x{rva:x} rcx=0x{rcx:x} rdx=0x{rdx:x} r8=0x{r8:x} r9=0x{r9:x} rcx_q=[0x{:x} 0x{:x} 0x{:x}] rdx_f=[0x{:x} 0x{:x} 0x{:x} 0x{:x} 0x{:x} 0x{:x}] desc12=0x{:x}",
                rd(rcx), rd(rcx+8), rd(rcx+0x10),
                rd4(rdx+0x2c), rd4(rdx+0x30), rd4(rdx+0x34), rd4(rdx+0x44), rd4(rdx+0x50), rd4(rdx+0x5c),
                rd2(rd(rcx)+0x12));
        }
    }
    // Wad load state machine trace: f_678aa0 dispatches per-category
    // handlers; level = state 8 / f_673d00 with its own manifest loop.
    if (rva == 0x678aa0 || rva == 0x673d00 || rva == 0x676680 || rva == 0x421040
        || rva == 0x67a4d0 || rva == 0x431b90)
        && std::env::var_os("GOW_GOTRACE").is_some()
    {
        let rd = |a: u64| -> u64 { if plausible_mem(a, 8) { *(a as *const u64) } else { 0 } };
        let rd4 = |a: u64| -> u64 { if plausible_mem(a, 4) { *(a as *const u32) as u64 } else { 0 } };
        let state = rd4(0x1422e34b0);
        let sub = rd4(0x142d438f4);
        static LAST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(u64::MAX);
        let key = (state << 32) | sub;
        if rva != 0x678aa0 || LAST.swap(key, std::sync::atomic::Ordering::Relaxed) != key {
            let bf0 = rd(0x144fe9bf0);
            let mut nm = String::new();
            let mut p = bf0 + 0x84;
            while bf0 != 0 && plausible_mem(p, 1) && nm.len() < 64 {
                let b = *(p as *const u8);
                if b == 0 { break; }
                nm.push(b as char);
                p += 1;
            }
            crate::glog!("[gow.wadsm] f_{rva:x} state={state} sub={sub} rcx=0x{:x} rdx=0x{:x} slots bc0=0x{:x} bc8=0x{:x} bd0=0x{:x} bd8=0x{:x} bf0=0x{bf0:x} bf0name={nm:?} bf0flags=0x{:x} wad6950=0x{:x} manifest=0x{:x} mancount={}",
                c.gpr.rcx, c.gpr.rdx,
                rd(0x144fe9bc0), rd(0x144fe9bc8), rd(0x144fe9bd0), rd(0x144fe9bd8),
                rd4(bf0 + 0x20), rd(0x1422c6950),
                rd(0x14506c720), rd4(rd(0x14506c720) + 8));
        }
    }
    // Connect structure trace (entityZone02): dump each wad's chunk list
    // once per distinct signature at f_4a87a0 entry: categories present,
    // per-category asset vtable / dep wad / skip value vs byte[wad+0xa].
    if (rva == 0x4a87a0 || rva == 0x672890 || rva == 0x60d4b0
        || rva == 0x41f440 || rva == 0x41f080 || rva == 0x4e90a0)
        && std::env::var_os("GOW_CONNECTTRACE").is_some()
    {
        let rd = |a: u64| -> u64 { if plausible_mem(a, 8) { *(a as *const u64) } else { 0 } } ;
        let rd4 = |a: u64| -> u64 { if plausible_mem(a, 4) { *(a as *const u32) as u64 } else { 0 } } ;
        let name18 = |d: u64| -> String {
            let mut s = String::new();
            let mut p = d + 0x18;
            while plausible_mem(p, 1) && s.len() < 64 {
                let b = *(p as *const u8);
                if !(0x20..0x7f).contains(&b) { break; }
                s.push(b as char); p += 1;
            }
            s
        };
        if rva == 0x41f440 || rva == 0x4e90a0 || rva == 0x41f080 {
            // Load dispatch: type1 = GO desc register (f_4e90a0),
            // type46 = GO aliases (f_41f080); both insert into scope-top.
            let desc = c.gpr.rcx;
            let ty = if plausible_mem(desc, 2) { *(desc as *const u16) } else { 0 };
            let flags = if plausible_mem(desc + 2, 2) { *((desc + 2) as *const u16) } else { 0 };
            if rva == 0x41f440 && ty != 1 && ty != 46 {
                static COMBOS: OnceLock<Mutex<std::collections::HashMap<u32, u64>>> = OnceLock::new();
                let combos = COMBOS.get_or_init(|| Mutex::new(std::collections::HashMap::new()));
                let mut m = combos.lock().unwrap();
                let n = m.entry(((ty as u32) << 16) | flags as u32).or_insert(0);
                *n += 1;
                if *n == 1 || *n % 5000 == 0 {
                    crate::glog!("[gow.ct] dispatch type={ty} flags=0x{flags:x} count={} scope_depth={}", *n, rd4(0x14123bfbc));
                }
            } else {
                let scope_top = rd(0x14123c050 + rd4(0x14123bfbc).saturating_sub(1) * 8);
                if rva == 0x41f080 {
                    // entries: [data]=count, each 0x48 from data+4, name at +0
                    let count = rd4(c.gpr.rdx);
                    let mut names = String::new();
                    for i in 0..count.min(8) {
                        let e = c.gpr.rdx + 4 + i * 0x48;
                        let mut s = String::new();
                        let mut p = e;
                        while plausible_mem(p, 1) && s.len() < 48 {
                            let b = *(p as *const u8);
                            if !(0x20..0x7f).contains(&b) { break; }
                            s.push(b as char); p += 1;
                        }
                        names.push_str(&format!(" {s:?}"));
                    }
                    crate::glog!("[gow.ct] alias46 desc_name={:?} flags=0x{flags:x} entries={count} first=[{names}] scope_depth={} scope_top=0x{scope_top:x}",
                        name18(desc), rd4(0x14123bfbc));
                } else {
                    crate::glog!("[gow.ct] {} type={ty} flags=0x{flags:x} name={:?} desc4=0x{:x} data=0x{:x} data_byte={} scope_depth={} scope_top=0x{scope_top:x}",
                        if rva == 0x41f440 { "dispatch" } else { "godesc1" },
                        name18(desc), rd4(desc + 4), c.gpr.rdx,
                        if plausible_mem(c.gpr.rdx, 1) { *(c.gpr.rdx as *const u8) } else { 0 },
                        rd4(0x14123bfbc));
                }
            }
        } else if rva == 0x60d4b0 {
            crate::glog!("[gow.ct] placeholder-req hash=0x{:x} count={} scope_depth={} scope_top=0x{:x}",
                c.gpr.rcx, c.gpr.rdx, rd4(0x14123bfbc),
                rd(0x14123c050 + rd4(0x14123bfbc).saturating_sub(1) * 8));
        } else if rva == 0x672890 {
            let mut s = String::new();
            let mut p = c.gpr.rdx;
            while plausible_mem(p, 1) && s.len() < 64 {
                let b = *(p as *const u8);
                if b == 0 { break; }
                s.push(b as char); p += 1;
            }
            crate::glog!("[gow.ct] wad-final wad=0x{:x} name={s:?} type={} id_a={} chunks=0x{:x} scope78=0x{:x}",
                c.gpr.rcx,
                if plausible_mem(c.gpr.rcx + 8, 1) { *((c.gpr.rcx + 8) as *const u8) } else { 0 },
                if plausible_mem(c.gpr.rcx + 0xa, 1) { *((c.gpr.rcx + 0xa) as *const u8) } else { 0 },
                rd(c.gpr.rcx + 0x48), rd(c.gpr.rcx + 0x78));
        } else {
            let wad = c.gpr.rcx;
            // Signature over chunk list so repeat connects stay silent.
            let mut sig = wad ^ rd(wad + 0x48).rotate_left(17);
            let mut chunk = rd(wad + 0x48);
            let mut nch = 0u64;
            while chunk != 0 && nch < 512 {
                sig = sig.wrapping_mul(0x100000001b3) ^ rd4(chunk + 8) ^ chunk.rotate_left(7);
                chunk = rd(chunk);
                nch += 1;
            }
            static SEEN: OnceLock<Mutex<std::collections::HashSet<u64>>> = OnceLock::new();
            let seen = SEEN.get_or_init(|| Mutex::new(std::collections::HashSet::new()));
            if seen.lock().unwrap().insert(sig) {
                let id_a = if plausible_mem(wad + 0xa, 1) { *((wad + 0xa) as *const u8) } else { 0 };
                crate::glog!("[gow.ct] connect wad=0x{wad:x} type={} id_a={id_a} chunks={nch} q=[0x{:x} 0x{:x} 0x{:x} 0x{:x} 0x{:x} 0x{:x} 0x{:x} 0x{:x} 0x{:x} 0x{:x} 0x{:x} 0x{:x} 0x{:x} 0x{:x} 0x{:x} 0x{:x} 0x{:x}] scope_depth={}",
                    if plausible_mem(wad + 8, 1) { *((wad + 8) as *const u8) } else { 0 },
                    rd(wad), rd(wad+8), rd(wad+0x10), rd(wad+0x18), rd(wad+0x20), rd(wad+0x28),
                    rd(wad+0x30), rd(wad+0x38), rd(wad+0x40), rd(wad+0x48), rd(wad+0x50), rd(wad+0x58),
                    rd(wad+0x60), rd(wad+0x68), rd(wad+0x70), rd(wad+0x78), rd(wad+0x80),
                    rd4(0x14123bfbc));
                let mut chunk = rd(wad + 0x48);
                let mut ci = 0u64;
                while chunk != 0 && ci < 64 {
                    let mask = rd4(chunk + 8);
                    let mut cats = String::new();
                    for cat in 0..13u64 {
                        if mask & (1 << cat) != 0 {
                            let asset = rd(chunk + cat * 8 + 0x78);
                            let dep = rd(chunk + cat * 8 + 0x10);
                            let skipv = rd4(chunk + cat * 4 + 0xe0);
                            cats.push_str(&format!(" [{cat} asset=0x{asset:x} vt=0x{:x} dep=0x{dep:x} skipv={skipv}]",
                                rd(asset).wrapping_sub(c.image_base)));
                        }
                    }
                    crate::glog!("[gow.ct]   chunk{ci}=0x{chunk:x} mask=0x{mask:x} q8=0x{:x}{cats}", rd(chunk + 8));
                    chunk = rd(chunk);
                    ci += 1;
                }
            }
        }
    }
    // Instance-creation trace (entityZone02): desc goentityzone02 registers
    // (type1 flags 0x3d) but no instance/alias entityZone02 is created.
    // Log register/placeholder-create entries deduped by parent hash, and
    // every lookup of the entityZone02 hash, with caller + call ring.
    if (rva == 0x60ecb0 || rva == 0x60dd80 || rva == 0x423100 || rva == 0x60eda0
        || rva == 0x60d4b0 || rva == 0x672890 || rva == 0x423190 || rva == 0x673d00 || rva == 0x4e90a0
        || rva == 0x468880 || rva == 0x4f1e90 || rva == 0x4ef500 || rva == 0x4b45b0 || rva == 0x787dc0 || rva == 0x156370 || rva == 0x156484 || rva == 0x786ae0 || rva == 0x60b9c0 || rva == 0x783820 || rva == 0x786a80 || rva == 0x7a6010 || rva == 0x9480b0 || rva == 0x547a60 || rva == 0x1957f0 || rva == 0x546370)
        && std::env::var_os("GOW_INSTTRACE").is_some()
    {
        let rd = |a: u64| -> u64 { if plausible_mem(a, 8) { *(a as *const u64) } else { 0 } };
        let rd4 = |a: u64| -> u64 { if plausible_mem(a, 4) { *(a as *const u32) as u64 } else { 0 } };
        let ra = if plausible_mem(c.gpr.rsp, 8) { *(c.gpr.rsp as *const u64) } else { 0 };
        let ra = ra.wrapping_sub(0x140000000);
        let cstr = |p0: u64| -> String {
            let mut s = String::new();
            let mut p = p0;
            while plausible_mem(p, 1) && s.len() < 64 {
                let b = *(p as *const u8);
                if !(0x20..0x7f).contains(&b) { break; }
                s.push(b as char); p += 1;
            }
            s
        };
        const EZ: u64 = 0xea764e493c4c5990;
        if rva == 0x9480b0 || rva == 0x547a60 || rva == 0x1957f0 || rva == 0x546370 {
            // zoneObj origin: f_547a60(L,handle) pushes nil for even/0
            // handle; f_60b9c0(L,GO) passes 0 when bit0 of GO+0x278 clear;
            // Parent getter f_1957f0 returns 0 values when [GO+0x28]==0;
            // __index core f_546370 miss pushes nil. Log Lua arg TValues:
            // ci=[L+0x20], base=[ci], argN at base+0x10+(N-1)*0x10.
            let l = c.gpr.rcx;
            let base = rd(rd(l + 0x20));
            let arg = |n: u64| (rd(base + n * 0x10), rd(base + n * 0x10 + 8));
            let (a1v, a1t) = arg(1);
            let (a2v, a2t) = arg(2);
            if rva == 0x546370 {
                let key = cstr(c.gpr.r9);
                if matches!(key.as_str(), "Parent" | "SubObject" | "SetEntityZoneHandler" | "GetZones" | "FindGameObject") {
                    crate::glog!("[gow.inst] index546370 type=0x{:x} key={key:?} box=0x{:x} arg1=[0x{a1v:x} tt=0x{a1t:x}] ra=0x{ra:x} trace={}",
                        c.gpr.rcx, rd(c.gpr.rsp + 0x20), format_trace(c));
                }
            } else if rva == 0x547a60 {
                static BCNT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
                let bn = BCNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                if c.gpr.rdx & 1 == 0 || bn <= 50 {
                    crate::glog!("[gow.inst] box547a60 #{bn} L=0x{l:x} handle=0x{:x} nil={} top=0x{:x} ra=0x{ra:x} trace={}",
                        c.gpr.rdx, c.gpr.rdx & 1 == 0, rd(l + 0x10), format_trace(c));
                }
            } else {
                crate::glog!("[gow.inst] zone f_{rva:x} L=0x{l:x} arg1=[0x{a1v:x} tt=0x{a1t:x}] arg2=[0x{a2v:x} tt=0x{a2t:x}] ra=0x{ra:x} trace={}",
                    format_trace(c));
            }
        } else if rva == 0x786a80 || rva == 0x783820 || rva == 0x7a6010 {
            // Lua bindings FindGameObject/GetGameObject/GetZones:
            // rcx = lua_State; dump state qwords + string candidates.
            crate::glog!("[gow.inst] luabind f_{rva:x} L=0x{:x} rdx=0x{:x} r8=0x{:x} r9=0x{:x} Lq=[0x{:x} 0x{:x} 0x{:x} 0x{:x} 0x{:x} 0x{:x} 0x{:x} 0x{:x}] s_rdx={:?} s_r8={:?} ra=0x{ra:x} trace={}",
                c.gpr.rcx, c.gpr.rdx, c.gpr.r8, c.gpr.r9,
                rd(c.gpr.rcx), rd(c.gpr.rcx+8), rd(c.gpr.rcx+0x10), rd(c.gpr.rcx+0x18),
                rd(c.gpr.rcx+0x20), rd(c.gpr.rcx+0x28), rd(c.gpr.rcx+0x30), rd(c.gpr.rcx+0x38),
                cstr(c.gpr.rdx), cstr(c.gpr.r8), format_trace(c));
        } else if rva == 0x60b9c0 {
            // PushGO(L,GO): nil iff GO==0 or bit0 of GO+0x278 clear.
            let go = c.gpr.rdx;
            crate::glog!("[gow.inst] pushGO60b9c0 L=0x{:x} GO=0x{go:x} name={:?} dword278=0x{:x} word280=0x{:x} dword284=0x{:x} parent=0x{:x} nil={} ra=0x{ra:x} trace={}",
                c.gpr.rcx, cstr(rd(go + 0x38)), rd4(go + 0x278),
                if plausible_mem(go + 0x280, 2) { *((go + 0x280) as *const u16) } else { 0 },
                rd4(go + 0x284), rd(go + 0x28),
                go == 0 || rd4(go + 0x278) & 1 == 0, format_trace(c));
        } else if rva == 0x156484 || rva == 0x786ae0 {
            crate::glog!("[gow.inst] f_{rva:x} rcx=0x{:x} rdx=0x{:x} r8=0x{:x} r9=0x{:x} gen630={} ra=0x{ra:x} trace={}",
                c.gpr.rcx, c.gpr.rdx, c.gpr.r8, c.gpr.r9, rd4(0x14506c630), format_trace(c));
        } else if rva == 0x156370 {
            crate::glog!("[gow.inst] filter156370 rcx=0x{:x} rdx=0x{:x} r8=0x{:x} r9=0x{:x} byte278=0x{:x} gen630={} tls58={} zero_vec=[0x{:x} 0x{:x}] xmm0={:x}/{:x} xmm1={:x}/{:x} ra=0x{ra:x} trace={}",
                c.gpr.rcx, c.gpr.rdx, c.gpr.r8, c.gpr.r9,
                if plausible_mem(c.gpr.rcx + 0x278, 1) { *((c.gpr.rcx + 0x278) as *const u8) } else { 0 },
                rd4(0x14506c630), rd4(rd(rd(c.teb + 0x58) + rd4(0x141227a90) * 8) + 0x58),
                rd(0x14506c620), rd(0x14506c628),
                c.xmm[0].0[0], c.xmm[0].0[1], c.xmm[1].0[0], c.xmm[1].0[1], format_trace(c));
        } else if rva == 0x468880 || rva == 0x4f1e90 || rva == 0x4ef500 || rva == 0x4b45b0 || rva == 0x787dc0 {
            // Level GO map: staging in f_4ef500 (name at inst+0x38, key =
            // hash(name+2)), map built by f_4b45b0, Lua lookup f_787dc0.
            static CNT: OnceLock<Mutex<std::collections::HashMap<u32, u64>>> = OnceLock::new();
            let cnt = CNT.get_or_init(|| Mutex::new(std::collections::HashMap::new()));
            let n = { let mut m = cnt.lock().unwrap(); let e = m.entry(rva).or_insert(0); *e += 1; *e };
            if rva == 0x787dc0 {
                let (mc, keys, vals) = (rd4(c.gpr.rcx + 0x2d8), rd(c.gpr.rcx + 0x2e0), rd(c.gpr.rcx + 0x2e8));
                let mut found = String::from("absent");
                for i in 0..mc.min(40000) {
                    if rd(keys + i * 8) == 0xea764e493c4c5990 {
                        let obj = rd(vals + i * 8);
                        found = format!("idx={i} obj=0x{obj:x} active_byte=0x{:x} byte278=0x{:x} dword278=0x{:x} name={:?} q=[0x{:x} 0x{:x} 0x{:x} 0x{:x} 0x{:x} 0x{:x} 0x{:x} 0x{:x} 0x{:x} 0x{:x}]",
                            if plausible_mem(obj + 0xc, 1) { *((obj + 0xc) as *const u8) } else { 0 },
                            if plausible_mem(obj + 0x278, 1) { *((obj + 0x278) as *const u8) } else { 0 },
                            rd4(obj + 0x278),
                            cstr(rd(obj + 0x38)),
                            rd(obj), rd(obj+8), rd(obj+0x10), rd(obj+0x18), rd(obj+0x20),
                            rd(obj+0x28), rd(obj+0x30), rd(obj+0x40), rd(obj+0x48), rd(obj+0x50));
                        break;
                    }
                }
                crate::glog!("[gow.inst] lua-lookup #{n} level=0x{:x} name={:?} r8=0x{:x} [r8]=0x{:x} r9=0x{:x} [r9]=[0x{:x} 0x{:x}] stack=[0x{:x} 0x{:x} 0x{:x}] mapcount={mc} zero_vec=[0x{:x} 0x{:x}] sentinel_ef6f08=0x{:x} ez={found} ra=0x{ra:x}",
                    c.gpr.rcx, cstr(c.gpr.rdx), c.gpr.r8, rd(c.gpr.r8), c.gpr.r9, rd(c.gpr.r9), rd(c.gpr.r9 + 8),
                    rd(c.gpr.rsp + 0x20), rd(c.gpr.rsp + 0x28), rd(c.gpr.rsp + 0x30),
                    rd(0x14506c620), rd(0x14506c628), rd4(0x140ef6f08));
            } else if rva == 0x4b45b0 {
                crate::glog!("[gow.inst] map-build #{n} wad=0x{:x} staging_count={} cur_wad=0x{:x} old_mapcount={} ra=0x{ra:x} trace={}",
                    c.gpr.rcx, rd4(0x142018970), rd(0x142018928), rd4(c.gpr.rcx + 0x2d8), format_trace(c));
            } else {
                // name candidates: inst+0x38 (f_4ef500/f_4f1e90 rcx=inst?),
                // desc+0x30 (f_468880 rdx=desc, inst=desc-8)
                let nm = if rva == 0x468880 { cstr(rd(c.gpr.rdx + 0x30)) } else { cstr(rd(c.gpr.rcx + 0x38)) };
                if nm.to_ascii_lowercase().contains("entityzone") || n % 2000 == 0 {
                    crate::glog!("[gow.inst] f_{rva:x} #{n} rcx=0x{:x} rdx=0x{:x} r8=0x{:x} name={nm:?} dword0=0x{:x} ctxwin={} staging={} cur_wad=0x{:x} ra=0x{ra:x} trace={}",
                        c.gpr.rcx, c.gpr.rdx, c.gpr.r8,
                        rd4(if rva == 0x468880 { c.gpr.rdx } else { c.gpr.rcx + 8 }),
                        rd4(0x1422a98b4), rd4(0x142018970), rd(0x142018928), format_trace(c));
                }
            }
        } else if rva == 0x4e90a0 {
            if cstr(c.gpr.rcx + 0x18).to_ascii_lowercase().contains("entityzone") {
                crate::glog!("[gow.inst] godesc record=0x{:x} name={:?} flags=0x{:x} dword4=0x{:x} tmpl=0x{:x} tmpl_byte={} scope_depth={} trace={}",
                    c.gpr.rcx, cstr(c.gpr.rcx + 0x18),
                    if plausible_mem(c.gpr.rcx + 2, 2) { *((c.gpr.rcx + 2) as *const u16) } else { 0 },
                    rd4(c.gpr.rcx + 4), c.gpr.rdx,
                    if plausible_mem(c.gpr.rdx, 1) { *(c.gpr.rdx as *const u8) } else { 0 },
                    rd4(0x14123bfbc), format_trace(c));
            }
        } else if rva == 0x673d00 {
            // Level tick: manifest placeholder loop is time-sliced; flag
            // 0x1000 at [bf0+0x20] can advance state past unfinished loop.
            static LAST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(u64::MAX);
            let bf0 = rd(0x144fe9bf0);
            let key = rd4(0x142d438f4) << 32 | rd4(bf0 + 0x20);
            if LAST.swap(key, std::sync::atomic::Ordering::Relaxed) != key {
                crate::glog!("[gow.inst] leveltick sub={} bf0=0x{bf0:x} bf0flags=0x{:x} manifest=0x{:x} mancount={} idx71c={} idx728={} scope_depth={}",
                    rd4(0x142d438f4), rd4(bf0 + 0x20), rd(0x14506c720),
                    rd4(rd(0x14506c720) + 8), rd4(0x14506c71c), rd4(0x14506c728), rd4(0x14123bfbc));
                if rd4(0x142d438f4) == 8 {
                    for ty in 0..4u64 {
                        let mgr = rd(0x14123b5d0 + ty * 8);
                        let vt = rd(mgr);
                        crate::glog!("[gow.inst] manager[{ty}]=0x{mgr:x} vt=0x{vt:x} slots20=0x{:x} 28=0x{:x} 30=0x{:x} 38=0x{:x} 48=0x{:x} 58=0x{:x} 60=0x{:x} 88=0x{:x} 90=0x{:x}",
                            rd(vt+0x20).wrapping_sub(0x140000000), rd(vt+0x28).wrapping_sub(0x140000000),
                            rd(vt+0x30).wrapping_sub(0x140000000), rd(vt+0x38).wrapping_sub(0x140000000),
                            rd(vt+0x48).wrapping_sub(0x140000000), rd(vt+0x58).wrapping_sub(0x140000000),
                            rd(vt+0x60).wrapping_sub(0x140000000), rd(vt+0x88).wrapping_sub(0x140000000),
                            rd(vt+0x90).wrapping_sub(0x140000000));
                    }
                }
            }
        } else if rva == 0x423100 || rva == 0x423190 || rva == 0x60eda0 {
            // f_423100(rcx=hash); f_423190(rcx=name); f_60eda0(rcx=desc)
            let hit = (rva == 0x423100 && c.gpr.rcx == EZ)
                || (rva == 0x423190 && cstr(c.gpr.rcx).eq_ignore_ascii_case("entityZone02"))
                || (rva == 0x60eda0 && cstr(c.gpr.rcx + 0x18).eq_ignore_ascii_case("goentityzone02"));
            if hit {
                crate::glog!("[gow.inst] LOOKUP f_{rva:x} entityZone02 rcx=0x{:x} rdx=0x{:x} r8=0x{:x} r9=0x{:x} ra=0x{ra:x} scope_depth={} trace={}",
                    c.gpr.rcx, c.gpr.rdx, c.gpr.r8, c.gpr.r9, rd4(0x14123bfbc), format_trace(c));
            }
        } else if rva == 0x672890 {
            crate::glog!("[gow.inst] wad-final wad=0x{:x} name={:?} ra=0x{ra:x} scope_depth={}",
                c.gpr.rcx, cstr(c.gpr.rdx), rd4(0x14123bfbc));
        } else if rva == 0x60d4b0 {
            crate::glog!("[gow.inst] placeholder-req hash=0x{:x} count={} ra=0x{ra:x} scope_depth={} trace={}",
                c.gpr.rcx, c.gpr.rdx, rd4(0x14123bfbc), format_trace(c));
        } else {
            // f_60ecb0 register(ent=rcx) / f_60dd80 placeholder(rcx,rdx=desc?)
            static SEEN: OnceLock<Mutex<std::collections::HashSet<(u32, u64)>>> = OnceLock::new();
            static TOTAL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let total = TOTAL.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
            let ent = c.gpr.rcx;
            let parent_hash = rd(ent + 0x30);
            let seen = SEEN.get_or_init(|| Mutex::new(std::collections::HashSet::new()));
            // Dedup by desc name: f_60dd80 desc is rdx, f_60ecb0 desc is [ent+0x30].
            let dname = if rva == 0x60dd80 { cstr(c.gpr.rdx + 0x18) } else { cstr(parent_hash + 0x18) };
            let mut nh = 0u64;
            for b in dname.bytes() { nh = nh.wrapping_mul(0x100000001b3) ^ b as u64; }
            let fresh = seen.lock().unwrap().insert((rva, nh));
            if fresh || total % 5000 == 0 {
                crate::glog!("[gow.inst] #{} f_{rva:x} rcx=0x{:x} rdx=0x{:x} r8=0x{:x} r9=0x{:x} ra=0x{ra:x} scope_depth={} ent_q=[0x{:x} 0x{:x} 0x{:x} 0x{:x} 0x{:x} 0x{:x} 0x{:x} 0x{:x} 0x{:x} 0x{:x} 0x{:x} 0x{:x}] name18={:?} name20={:?} rdxname18={:?} trace={}",
                    total, c.gpr.rcx, c.gpr.rdx, c.gpr.r8, c.gpr.r9, rd4(0x14123bfbc),
                    rd(ent), rd(ent+8), rd(ent+0x10), rd(ent+0x18), rd(ent+0x20), rd(ent+0x28),
                    rd(ent+0x30), rd(ent+0x38), rd(ent+0x40), rd(ent+0x48), rd(ent+0x50), rd(ent+0x58),
                    cstr(ent + 0x18), cstr(ent + 0x20), dname, format_trace(c));
            }
        }
    }
    // Wad connect trace: desc registration happens in per-asset connect
    // (vtbl+0x90 via f_4a87a0) with wad desc map pushed as scope by
    // f_4b8540. Log chunk/asset counts, deps, and BST inserts of interest.
    if (rva == 0x4b8540 || rva == 0x4a87a0 || rva == 0xcf8e10 || rva == 0x43db50)
        && std::env::var_os("GOW_GOTRACE").is_some()
    {
        let rd = |a: u64| -> u64 { if plausible_mem(a, 8) { *(a as *const u64) } else { 0 } };
        let rd4 = |a: u64| -> u64 { if plausible_mem(a, 4) { *(a as *const u32) as u64 } else { 0 } };
        if rva == 0x4b8540 {
            // rdx = wad+8; map at [rdx+0x70], chunks [wad+0x48]=[rdx+0x40],
            // deps [wad+0x88..+0x288] = [rdx+0x80..]
            let w8 = c.gpr.rdx;
            let deps = (0..64).filter(|&i| rd(w8 + 0x80 + i * 8) != 0).count();
            crate::glog!("[gow.connect] f_4b8540 wad8=0x{w8:x} type={} map=0x{:x} chunks=0x{:x} deps_nonnull={deps} scope_depth={}",
                if plausible_mem(w8, 1) { *(w8 as *const u8) } else { 0 },
                rd(w8 + 0x70), rd(w8 + 0x40), rd4(0x1423bfbc));
        } else if rva == 0x4a87a0 {
            crate::glog!("[gow.connect] f_4a87a0 rcx=0x{:x} rdx=0x{:x} [rcx]=0x{:x} [rdx]=0x{:x}",
                c.gpr.rcx, c.gpr.rdx, rd(c.gpr.rcx), rd(c.gpr.rdx));
        } else {
            // BST insert: log only entityZone02 / manifest hashes.
            // f_cf8e10(container+8, value, hash); f_43db50(container, name, value).
            let hit = |v: u64| v == 0xea764e493c4c5990 || v == 0xba56ddc10047567c
                || v == 0x159ad64e2ca2ec6b || v == 0xf6560c1be813e8c9;
            if hit(c.gpr.rdx) || hit(c.gpr.r8) {
                crate::glog!("[gow.connect] insert f_{rva:x} rcx=0x{:x} rdx=0x{:x} r8=0x{:x}",
                    c.gpr.rcx, c.gpr.rdx, c.gpr.r8);
            }
        }
    }
    // GO registry trace (For100_River entityZone02 Lua abort): log every
    // placeholder create / entity register / name lookup / wad final step
    // with hashes so a missing GO can be followed through connect phase.
    if (rva == 0x60ecb0 || rva == 0x60dd80 || rva == 0x4f8cf0 || rva == 0x672890
        || rva == 0x60eda0 || rva == 0x60d9e0 || rva == 0x423100 || rva == 0x672720 || rva == 0x60d4b0 || rva == 0x423190 || rva == 0x60d800 || rva == 0x60d660 || rva == 0x60d5c0 || rva == 0x673d00)
        && std::env::var_os("GOW_GOTRACE").is_some()
    {
        static GN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = GN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if n < 400_000 {
            let rd = |a: u64| -> u64 { if plausible_mem(a, 8) { *(a as *const u64) } else { 0 } };
            let ra = if plausible_mem(c.gpr.rsp, 8) { *(c.gpr.rsp as *const u64) } else { 0 };
            if rva == 0x60ecb0 {
                let ent = c.gpr.rcx;
                let w = if plausible_mem(ent + 0xe, 2) { *((ent + 0xe) as *const u16) as u64 } else { 0 };
                crate::glog!("[gow.go] #{n} register ent=0x{ent:x} q=[0x{:x} 0x{:x} 0x{:x} 0x{:x} 0x{:x} 0x{:x} 0x{:x} 0x{:x}] scene_word=0x{w:x} ra=0x{:x}",
                    rd(ent), rd(ent+8), rd(ent+0x10), rd(ent+0x18), rd(ent+0x20), rd(ent+0x28), rd(ent+0x30), rd(ent+0x58),
                    ra.wrapping_sub(c.image_base));
            } else if rva == 0x672890 {
                let mut s = String::new();
                let mut p = c.gpr.rdx;
                while plausible_mem(p, 1) && s.len() < 96 {
                    let b = *(p as *const u8);
                    if b == 0 { break; }
                    s.push(b as char);
                    p += 1;
                }
                crate::glog!("[gow.go] #{n} wad-final wad=0x{:x} name={s:?} [wad+0x50]=0x{:x} ra=0x{:x}",
                    c.gpr.rcx, rd(c.gpr.rcx + 0x50), ra.wrapping_sub(c.image_base));
            } else {
                let d = if rva == 0x60eda0 || rva == 0x4f8cf0 { c.gpr.rcx } else { c.gpr.rdx };
                // Descriptor name is inline at desc+0x20 (e.g. "goson00").
                let mut name = String::new();
                let mut p = d + 0x20;
                while plausible_mem(p, 1) && name.len() < 48 {
                    let b = *(p as *const u8);
                    if !(0x20..0x7f).contains(&b) { break; }
                    name.push(b as char);
                    p += 1;
                }
                crate::glog!("[gow.go] #{n} f_{rva:x} rcx=0x{:x} rdx=0x{:x} r8=0x{:x} r9=0x{:x} desc_q=[0x{:x} 0x{:x} 0x{:x} 0x{:x} 0x{:x} 0x{:x}] name={name:?} ra=0x{:x}",
                    c.gpr.rcx, c.gpr.rdx, c.gpr.r8, c.gpr.r9,
                    rd(d), rd(d+8), rd(d+0x10), rd(d+0x18), rd(d+0x20), rd(d+0x28),
                    ra.wrapping_sub(c.image_base));
            }
        }
    }
    if (rva == 0x468880 || rva == 0x4a8670)
        && std::env::var_os("GOW_ASSETTRACE").is_some() {
        let rd = |a: u64| -> u64 { if plausible_mem(a, 8) { *(a as *const u64) } else { 0 } };
        // only goHeroA00 descriptor (hash at desc+0x18)
        if rd(c.gpr.rdx + 0x18) == 0x5782715a9f6de3c8 {
            crate::glog!("[gow.asset] HERO f_{rva:x} rcx=0x{:x} [rcx]=0x{:x} rdx=0x{:x} r8=0x{:x} vt88=0x{:x} cur=0x{:x} trace={}",
                c.gpr.rcx, rd(c.gpr.rcx), c.gpr.rdx, c.gpr.r8,
                rd(rd(c.gpr.rcx) + 0x88), rd(c.gpr.rcx + 0x3320), format_trace(c));
            crate::glog!("[gow.asset] HERO stack=[0x{:x} 0x{:x} 0x{:x} 0x{:x} 0x{:x}] reg=[0x{:x} 0x{:x} 0x{:x} 0x{:x} 0x{:x} 0x{:x}]",
                rd(c.gpr.rcx+0x3220), rd(c.gpr.rcx+0x3228), rd(c.gpr.rcx+0x3230), rd(c.gpr.rcx+0x3238), rd(c.gpr.rcx+0x3240),
                rd(c.gpr.rcx+0x3330), rd(c.gpr.rcx+0x3338), rd(c.gpr.rcx+0x3340), rd(c.gpr.rcx+0x3348), rd(c.gpr.rcx+0x3350), rd(c.gpr.rcx+0x3358));
            let cur = rd(c.gpr.rcx + 0x3240);
            crate::glog!("[gow.asset] HERO cur_obj=0x{cur:x} q=[0x{:x} 0x{:x} 0x{:x}] word_e=0x{:x}",
                rd(cur), rd(cur+8), rd(cur+0x10),
                if plausible_mem(cur+0xe,2) { *((cur+0xe) as *const u16) } else { 0 });
            let idx = if plausible_mem(cur+0x10,2) { *((cur+0x10) as *const u16) as u64 } else { 0 };
            let scene = rd(c.gpr.rcx + 0x3330 + idx*8);
            let pool = rd(scene + 0x70);
            crate::glog!("[gow.asset] HERO idx={idx} scene=0x{scene:x} [scene]=0x{:x} pool70=0x{pool:x} pool_q=[0x{:x} 0x{:x} 0x{:x} 0x{:x}] scene70_88=[0x{:x} 0x{:x} 0x{:x} 0x{:x}]",
                rd(scene), rd(pool), rd(pool+8), rd(pool+0x10), rd(pool+0x20),
                rd(scene+0x70), rd(scene+0x78), rd(scene+0x80), rd(scene+0x88));
            crate::glog!("[gow.asset] HERO pool30=0x{:x} pool38=0x{:x} ctx_q=[0x{:x} 0x{:x} 0x{:x}]",
                rd(pool+0x30), rd(pool+0x38), rd(rd(pool+0x20)), rd(rd(pool+0x20)+0x58), rd(rd(pool+0x20)+0x60));
        }
    }
    if (rva == 0x4f8cf0 || rva == 0x423100 || rva == 0x60eda0 || rva == 0x60d8b0 || rva == 0xc3390
        || rva == 0x672890 || rva == 0x672720 || rva == 0x60dd80 || rva == 0x60ecb0
        || rva == 0x60d9e0 || rva == 0x431b90 || rva == 0x4b45b0
        || rva == 0x672790 || rva == 0x672290 || rva == 0x60e0b0 || rva == 0x60e4b0 || rva == 0x60e5a0 )
        && std::env::var_os("GOW_ASSETTRACE").is_some() {
        // Asset lookup by name-hash (f_6f1fa6 call site): returning null
        // makes the caller deref word[6] and MISSCALL, then the main fence
        // never completes (run170 freeze at ~735s). Log hash/args/caller.
        // Extended: why goHeroA00 (0x5782715a9f6de3c8) never gets a
        // placeholder. f_60dd80 creates placeholders, f_672890 is the wad
        // final step that should call it, f_423100 is the gate that can
        // zero the hash, f_60ecb0 registers entities (silent drop if the
        // parent placeholder is missing).
        static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        if N.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 30000 {
            let ra = if plausible_mem(c.gpr.rsp, 8) { *(c.gpr.rsp as *const u64) } else { 0 };
            let rd = |a: u64| -> u64 { if plausible_mem(a, 8) { *(a as *const u64) } else { 0 } };
            crate::glog!("[gow.asset] f_{rva:x} rcx=0x{:x} rdx=0x{:x} r8=0x{:x} r9=0x{:x} ra=0x{:x} g_b680=0x{:x} g_bfbc=0x{:x} trace={}",
                c.gpr.rcx, c.gpr.rdx, c.gpr.r8, c.gpr.r9,
                ra.wrapping_sub(c.image_base),
                rd(c.image_base + 0x123b680), rd(c.image_base + 0x123bfbc),
                format_trace(c));
            // Handler for the type byte (hash&0xff): is it registered, and
            // do vtable slots +0x20 (create) / +0x28 (connect) point into
            // the image? Table at image+0x123b5d0.
            let hash = if rva == 0x60dd80 || rva == 0x60d8b0 || rva == 0x423100 {
                c.gpr.rdx
            } else if rva == 0x60eda0 || rva == 0x4f8cf0 {
                c.gpr.rcx
            } else { 0 };
            if hash != 0 {
                let handler = rd(c.image_base + 0x123b5d0 + (hash & 0xff) * 8);
                let vt = rd(handler);
                crate::glog!("[gow.asset]   hash=0x{hash:x} type=0x{:x} handler=0x{handler:x} vt=0x{vt:x} v20=0x{:x} v28=0x{:x} v90=0x{:x}",
                    hash & 0xff, rd(vt + 0x20), rd(vt + 0x28), rd(vt + 0x90));
            }
            if rva == 0x60ecb0 || rva == 0x60d9e0 {
                let ent = if rva == 0x60ecb0 { c.gpr.rcx } else { c.gpr.rdx };
                let w = if plausible_mem(ent + 0xe, 2) {
                    *( (ent + 0xe) as *const u16) as u64
                } else { 0 };
                crate::glog!("[gow.asset]   ent=0x{ent:x} [ent]=0x{:x} parent_hash=0x{:x} scene_word=0x{w:x} sub58_vt=0x{:x}",
                    rd(ent), rd(ent + 0x30), rd(ent + 0x58));
            }
            if rva == 0x672890 {
                // rdx points at the wad name string.
                let mut s = String::new();
                let mut p = c.gpr.rdx;
                while plausible_mem(p, 1) && s.len() < 96 {
                    let b = *(p as *const u8);
                    if b == 0 { break; }
                    s.push(b as char);
                    p += 1;
                }
                crate::glog!("[gow.asset]   wad=0x{:x} name={s:?} [wad+0x50]=0x{:x}",
                    c.gpr.rcx, rd(c.gpr.rcx + 0x50));
            }
            if rva == 0x60e5a0 || rva == 0x60e4b0 {
                let d = c.gpr.rcx;
                crate::glog!("[gow.asset]   inst/place=0x{d:x} q=[0x{:x} 0x{:x} 0x{:x} 0x{:x}] byte8=0x{:x} bytec=0x{:x}",
                    rd(d), rd(d+8), rd(d+0x10), rd(d+0x18),
                    if plausible_mem(d+8,1) { *((d+8) as *const u8) } else { 0 },
                    if plausible_mem(d+0xc,1) { *((d+0xc) as *const u8) } else { 0 });
            }
            if rva == 0x60eda0 || rva == 0x60dd80 || rva == 0x60e0b0 {
                let d = if rva == 0x60eda0 { c.gpr.rcx } else { c.gpr.rdx };
                crate::glog!("[gow.asset]   desc=0x{d:x} q=[0x{:x} 0x{:x} 0x{:x} 0x{:x} 0x{:x} 0x{:x}] byte0=0x{:x}",
                    rd(d), rd(d+8), rd(d+0x10), rd(d+0x18), rd(d+0x20), rd(d+0x28),
                    if plausible_mem(d,1) { *(d as *const u8) } else { 0 });
            }
            if rva == 0x60d8b0 {
                // Dump the tree the failing lookup walks: placeholder
                // hashes in node+0x3f0 list and child slots node+0x88.
                let node = c.gpr.rcx;
                let head = node.wrapping_add(0x3f0);
                let mut hashes = String::new();
                let mut e = rd(head);
                for _ in 0..128 {
                    if e == head || e == 0 { break; }
                    let obj = rd(e + 0x10);
                    hashes.push_str(&format!("0x{:x}(refs={} free={} cap={}) ",
                        rd(obj),
                        if plausible_mem(obj + 8, 4) { *((obj + 8) as *const u32) } else { 0 },
                        if plausible_mem(obj + 0xc, 4) { *((obj + 0xc) as *const u32) } else { 0 },
                        if plausible_mem(obj + 0x14, 4) { *((obj + 0x14) as *const u32) } else { 0 }));
                    e = rd(e);
                }
                let mut kids = String::new();
                for k in 0..64u64 {
                    let v = rd(node + 0x88 + k * 8);
                    if v != 0 { kids.push_str(&format!("[{k}]=0x{v:x} ")); }
                }
                crate::glog!("[gow.asset]   TREE node=0x{node:x} placeholders: {hashes}| children: {kids}");
            }
        }
    }
    if rva == 0x4f1e90 && std::env::var_os("GOW_STACKWATCH").is_some() {
        STACKWATCH.store(c.gpr.rsp, std::sync::atomic::Ordering::Relaxed);
    }
    // Allocator-pool diagnostic (env-gated): f_40bf10(pool,size,align) is
    // returning low offsets (0x10, 0x3ff660) in the singleton factory,
    // which corrupts every object built on it. Log pool identity/bounds
    // and pool creation f_40bbe0(base,size,name,...) to find the bad pool.
    if (rva == 0x40ea10 || rva == 0x40e030 || rva == 0x9c5940 || rva == 0x4b9ab0)
        && std::env::var_os("GOW_FILETRACE").is_some()
    {
        let rdstr = |a: u64| -> String {
            if !plausible_mem(a, 1) { return format!("<bad 0x{a:x}>"); }
            let mut s = String::new();
            let mut p = a as *const u8;
            unsafe {
                while plausible_mem(p as u64, 1) && *p != 0 && s.len() < 160 {
                    s.push(*p as char);
                    p = p.add(1);
                }
            }
            s
        };
        crate::glog!("[gow.path] f_{rva:x} rcx=0x{:x}({:?}) rdx=0x{:x}({:?}) r8=0x{:x}({:?}) r9=0x{:x}({:?})",
            c.gpr.rcx, rdstr(c.gpr.rcx), c.gpr.rdx, rdstr(c.gpr.rdx),
            c.gpr.r8, rdstr(c.gpr.r8), c.gpr.r9, rdstr(c.gpr.r9));
    }
    // Lua GC cadence (run 249: geometry burst ~frame 5340, then Lua OOM
    // in the 2MB goheroa00 heap). f_5a6fc0(out,L,budget_us) loops
    // luaC_step (f_9f3280) until a QPC wall-clock budget expires; each
    // iteration only retires 3200 bytes of GCdebt. Lifted execution is
    // ~40x slower than native per frame, so the same wall budget buys
    // ~40x less GC work per frame while allocation per frame is
    // unchanged -- the collector starves. GOW_LUA_GC_BUDGET_SCALE
    // multiplies the guest budget (microseconds) to compensate; the
    // honest long-term fix is budgeting in guest work/frames.
    if rva == 0x5a6fc0 || rva == 0x5a6ed0 || rva == 0x9f3280 || rva == 0x5a6120 {
        lua_gc_hook(c, rva);
    }
    if (rva == 0x9ec6c0 || rva == 0x9ec420) && std::env::var_os("GOW_LUATRACE").is_some() {
        // luaH_resize/rehash: "table overflow" in WAD_R_Perm VM. Log args
        // and the table header qwords to see which size went giant.
        let rd = |a: u64| -> u64 { if plausible_mem(a, 8) { *(a as *const u64) } else { 0 } };
        let t = c.gpr.rdx; // luaH_resize(L, t, nasize, nhsize) guess; log all
        crate::glog!("[gow.lua] f_{rva:x} rcx=0x{:x} rdx=0x{:x} r8=0x{:x} r9=0x{:x} [rdx]=[{:x} {:x} {:x} {:x} {:x} {:x}] trace={}",
            c.gpr.rcx, c.gpr.rdx, c.gpr.r8, c.gpr.r9,
            rd(t), rd(t+8), rd(t+16), rd(t+24), rd(t+32), rd(t+40), format_trace(c));
    }
    if (rva == 0x60dd80 || rva == 0x4f1e90 || rva == 0x592770 || rva == 0x54de50 || rva == 0x1029c0 || rva == 0xbb8f90 || rva == 0xbb9280 || rva == 0xc1e5d0 || rva == 0xbc27b0 || rva == 0xbc24d4)
        && std::env::var_os("GOW_SPAWNTRACE").is_some()
    {
        static SN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        if SN.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 200 {
            let ra = if plausible_mem(c.gpr.rsp, 8) { *(c.gpr.rsp as *const u64) } else { 0 };
            crate::glog!("[gow.spawn] f_{rva:x} rcx=0x{:x} rdx=0x{:x} r8=0x{:x} r9=0x{:x} rbx=0x{:x} rdi=0x{:x} rsi=0x{:x} r12=0x{:x} r13=0x{:x} r14=0x{:x} r15=0x{:x} ra=0x{:x} trace={}",
                c.gpr.rcx, c.gpr.rdx, c.gpr.r8, c.gpr.r9, c.gpr.rbx, c.gpr.rdi, c.gpr.rsi,
                c.gpr.r12, c.gpr.r13, c.gpr.r14, c.gpr.r15,
                ra.wrapping_sub(c.image_base), format_trace(c));
        }
    }
    if rva == 0x3eb970 && std::env::var_os("GOW_COOKIETRACE").is_some() {
        // __security_check_cookie(rcx): log only failures with caller RA.
        let cookie = if plausible_mem(0x14105a208, 8) { *(0x14105a208 as *const u64) } else { 0 };
        if c.gpr.rcx != cookie {
            let ra = if plausible_mem(c.gpr.rsp, 8) { *(c.gpr.rsp as *const u64) } else { 0 };
            crate::glog!("[gow.cookie] FAIL rcx=0x{:x} ra=0x{ra:x} rsp=0x{:x} trace={}", c.gpr.rcx, c.gpr.rsp, format_trace(c));
        }
    }
    if (rva == 0x40bf10 || rva == 0x40bbe0 || rva == 0x40b640 || rva == 0x40b480 || rva == 0x4afb50 || rva == 0x9a8e90 || rva == 0x4ae0d0)
        && std::env::var_os("GOW_POOLTRACE").is_some()
    {
        static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if n < 3000 {
            let (rcx, rdx, r8) = (c.gpr.rcx, c.gpr.rdx, c.gpr.r8);
            let rd = |a: u64| -> u64 {
                if plausible_mem(a, 8) { *(a as *const u64) } else { 0 }
            };
            if rva == 0x40b640 {
                crate::glog!("[gow.pool] free pool=0x{rcx:x} ptr=0x{rdx:x} rsp=0x{:x} trace={}", c.gpr.rsp, format_trace(c));
            } else if rva == 0x40b480 || rva == 0x4afb50 || rva == 0x9a8e90 {
                crate::glog!("[gow.pool] alloc-top pool=0x{rcx:x} size=0x{rdx:x} align=0x{r8:x} rsp=0x{:x}", c.gpr.rsp);
            } else if rva == 0x4ae0d0 {
                // f_4ae0d0(pool?, desc?) — log args and *arg derefs; the
                // poisoned descriptor insertion has *desc < 0x10000.
                let d0 = rd(rcx);
                let d1 = rd(rdx);
                if (1..0x10000).contains(&d1) {
                    crate::glog!("[gow.pool] INSERT-LOW rcx=0x{rcx:x} *rcx=0x{d0:x} rdx=0x{rdx:x} *rdx=0x{d1:x} r8=0x{r8:x} rsp=0x{:x} trace={}", c.gpr.rsp, format_trace(c));
                }
            } else if rva == 0x40bbe0 {
                let name = if plausible_mem(r8, 1) {
                    let mut s = String::new();
                    let mut p = r8 as *const u8;
                    while plausible_mem(p as u64, 1) && *p != 0 && s.len() < 48 {
                        s.push(*p as char);
                        p = p.add(1);
                    }
                    s
                } else {
                    String::new()
                };
                crate::glog!("[gow.pool] create base=0x{rcx:x} size=0x{rdx:x} name={name:?} rsp=0x{:x}", c.gpr.rsp);
            } else {
                let (lo, hi, flags) = (rd(rcx + 0x48), rd(rcx + 0x50), rd(rcx + 0x58));
                // LUT spin: f_40bf10 returned 1 (pool fn-ptr miss leaving
                // rax=flags bit). Log fn-ptr + TLS pool index/ctx.
                let slot0 = if c.teb != 0 { rd(rd(c.teb + 0x58)) } else { 0 };
                crate::glog!("[gow.pool] alloc rva=0x{rva:x} pool=0x{rcx:x} size=0x{rdx:x} align=0x{r8:x} bounds=[0x{lo:x},0x{hi:x}) flags=0x{flags:x} fn60=0x{:x} tls_idx={} tls_ctx=0x{:x} rsp=0x{:x}",
                    rd(rcx + 0x60),
                    if slot0 != 0 { rd(slot0 + 0xc) as u32 as i32 } else { -999 },
                    if slot0 != 0 { rd(slot0 + 0x18) } else { 0 },
                    c.gpr.rsp);
            }
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn gow_import_call(cpu: *mut GowCpu, iat_rva: u32) {
    // The recompiler emits the guest's `call [IAT]` as this direct host call, so
    // control continues at the next generated instruction. Just run the handler.
    let _ = match IMPORT_RESOLVER.get() {
        Some(res) => res.as_ref().map(|r| r.call(cpu, iat_rva)).unwrap_or(false),
        None => false,
    };
}

/// TEB base for `gs:` accesses. The Windows TEB is a per-thread block; we keep a
/// zeroed region and hand its address out so `mov rax,[gs:0x30]` (the PEB/self
/// pointer slot) and similar reads return sane, non-faulting memory.
#[no_mangle]
pub unsafe extern "C" fn gow_teb_base(cpu: *mut GowCpu) -> u64 {
    (*cpu).teb
}

/// FS base (x64 stack canary is at fs:[0x28]); reuse the same block.
#[no_mangle]
pub unsafe extern "C" fn gow_fs_base(cpu: *mut GowCpu) -> u64 {
    (*cpu).teb
}

static IMPORT_RESOLVER: std::sync::OnceLock<
    Option<std::sync::Arc<crate::win32::ImportResolver>>,
> = std::sync::OnceLock::new();

pub fn set_import_resolver(r: std::sync::Arc<crate::win32::ImportResolver>) {
    let _ = IMPORT_RESOLVER.set(Some(r));
}

/// The process-wide import resolver (installed once by the JNI loader).
/// Hostcall thunks created by GetProcAddress fetch it here to dispatch by name.
pub fn import_resolver() -> Option<std::sync::Arc<crate::win32::ImportResolver>> {
    IMPORT_RESOLVER.get().and_then(|o| o.clone())
}

// ---------------------------------------------------------------------------
// C ABI shims for host-side end-to-end tests (ctest/flow_runner.c)
// ---------------------------------------------------------------------------

#[no_mangle]
pub extern "C" fn gow_cpu_new(image_base: u64, image_size: u64) -> *mut GowCpu {
    // Box keeps the image buffer alive for the CPU's lifetime.
    Box::into_raw(GowCpu::new(image_base, image_size as usize))
}

#[no_mangle]
pub unsafe extern "C" fn gow_register_fn(cpu: *mut GowCpu, rva: u32, f: GowFunc) {
    (*cpu).func_map.insert(rva, f);
}

#[no_mangle]
pub unsafe extern "C" fn gow_run_c(cpu: usize, entry_rva: u32) {
    let c = cpu as *mut GowCpu;
    // Route through gow_run but using the cpu's own func_map (already filled).
    (*c).call_depth = 1;
    gow_push64(c, STOP_RVA as u64);
    (*c).next_rva = entry_rva;
    let mut map_tmp: HashMap<u32, GowFunc> = std::mem::take(&mut (*c).func_map);
    std::mem::swap(&mut map_tmp, &mut (*c).func_map);
    gow_loop(c);
}

unsafe fn gow_loop(c: *mut GowCpu) {
    let cc = &mut *c;
    let mut steps: u64 = 0;
    while cc.next_rva != STOP_RVA {
        let rva = cc.next_rva;
        cc.rip = cc.image_base + rva as u64;
        cc.next_rva = STOP_RVA;
        if let Some(f) = cc.func_map.get(&rva).copied() {
            f(c);
        } else {
            cc.unimpl_hits += 1;
        }
        steps += 1;
        if steps > 5_000_000_000 { break; }
    }
}

#[no_mangle]
pub unsafe extern "C" fn gow_get_gpr(cpu: *mut GowCpu, idx: i32) -> u64 {
    let g = (*cpu).gpr;
    match idx { 0=>g.rax,1=>g.rcx,2=>g.rdx,3=>g.rbx,4=>g.rsp,5=>g.rbp,6=>g.rsi,7=>g.rdi,_=>0 }
}
#[no_mangle]
pub unsafe extern "C" fn gow_set_gpr(cpu: *mut GowCpu, idx: i32, v: u64) {
    let c = &mut *cpu;
    match idx { 0=>c.gpr.rax=v,1=>c.gpr.rcx=v,2=>c.gpr.rdx=v,3=>c.gpr.rbx=v,4=>c.gpr.rsp=v,5=>c.gpr.rbp=v,6=>c.gpr.rsi=v,7=>c.gpr.rdi=v,_=>{} }
}

#[no_mangle]
pub unsafe extern "C" fn gow_shift(cpu: *mut GowCpu, v: u64, n: u64, size_bits: u32, op: u32) -> u64 {
    let bits = size_bits.clamp(8, 64);
    let w = bits as u64;
    // x86 masks the count to 5 bits (6 in 64-bit mode).
    let n = if bits == 64 { n & 63 } else { n & 31 };
    let mask = if bits == 64 { u64::MAX } else { (1u64 << bits) - 1 };
    let r = match op {
        0 => (v << n) & mask,                        // shl
        1 => (v & mask) >> n.min(w - 1),             // shr
        2 => {                                       // sar
            let sv = if bits == 32 { (v as u32 as i32) as i64 } else if bits == 16 { (v as u16 as i16) as i64 } else if bits == 8 { (v as u8 as i8) as i64 } else { v as i64 };
            ((sv >> n.min(63)) as u64) & mask
        }
        3 => {                                       // rol
            let nn = n % w.max(1);
            ((v << nn) | (v >> (w - nn).max(0))) & mask
        }
        4 => {                                       // ror
            let nn = n % w.max(1);
            ((v >> nn) | (v << (w - nn).max(0))) & mask
        }
        _ => v,
    };
    // Flags: shifts set CF (last bit out), SF/ZF/PF from the result and
    // OF for count==1; AF is undefined. Leaving flags stale spun the
    // log2 loop at 0xc73c30 (`shr eax,1 / jne`) forever once eax hit 0.
    // Rotates only affect CF/OF. Count 0 leaves flags untouched.
    if n != 0 {
        let c = &mut *cpu;
        let msb = 1u64 << (bits - 1);
        let cf = match op {
            0 => if n <= w { (v >> (w - n)) & 1 } else { 0 },
            1 | 2 => if n <= w { (v >> (n - 1)) & 1 } else { 0 },
            3 => r & 1,
            4 => (r >> (bits - 1)) & 1,
            _ => 0,
        };
        let mut f = c.flags & (!FLAG_MASK | DF);
        if cf != 0 { f |= CF; }
        if op <= 2 {
            if r == 0 { f |= ZF; }
            if r & msb != 0 { f |= SF; }
            f |= parity(r);
        } else {
            f |= c.flags & (SF | ZF | PF);
        }
        if n == 1 {
            let of = match op {
                0 => ((r & msb) != 0) != (cf != 0),
                1 => (v & msb) != 0,
                2 => false,
                3 => ((r & msb) != 0) != (cf != 0),
                4 => ((r & msb) != 0) != ((r & (msb >> 1)) != 0),
                _ => false,
            };
            if of { f |= OF; }
        } else {
            f |= c.flags & OF;
        }
        c.flags = f & FLAG_MASK | (c.flags & !FLAG_MASK);
    }
    r
}

#[no_mangle]
pub unsafe extern "C" fn gow_bt(cpu: *mut GowCpu, a: u64, i: u64, _size_bits: u32, op: u32) -> u64 {
    let bit = (a >> (i % 64)) & 1;
    let c = &mut *cpu;
    c.flags = (c.flags & !CF) | (if bit != 0 { CF } else { 0 });
    match op {
        1 => a | (1u64 << (i % 64)),          // bts
        2 => a & !(1u64 << (i % 64)),         // btr
        3 => a ^ (1u64 << (i % 64)),          // btc
        _ => a,
    }
}

#[no_mangle]
pub unsafe extern "C" fn gow_bsf(cpu: *mut GowCpu, v: u64) -> u64 {
    let c = &mut *cpu;
    if v == 0 {
        c.flags |= ZF;
        0
    } else {
        c.flags &= !ZF;
        v.trailing_zeros() as u64
    }
}
#[no_mangle]
pub unsafe extern "C" fn gow_bsr(cpu: *mut GowCpu, v: u64) -> u64 {
    let c = &mut *cpu;
    if v == 0 {
        c.flags |= ZF;
        0
    } else {
        c.flags &= !ZF;
        63 - v.leading_zeros() as u64
    }
}

#[no_mangle]
pub unsafe extern "C" fn gow_stos(cpu: *mut GowCpu, size: u32, rep: u32) {
    // rep: 0=single, 1=REP/REPE, 2=REPNE. Ignoring REP zeroed only
    // nums[0] of Lua rehash -> garbage sizes -> "table overflow".
    let c = &mut *cpu;
    let dir = c.flags & DF != 0;
    let step = (size as u64) * if dir { u64::MAX } else { 1 };
    let src = if size == 1 { c.gpr.rax & 0xff } else if size == 2 { c.gpr.rax & 0xffff } else if size == 4 { c.gpr.rax & 0xffff_ffff } else { c.gpr.rax };
    if rep == 0 {
        gow_store(cpu, c.gpr.rdi, src, size);
        c.gpr.rdi = c.gpr.rdi.wrapping_add(step);
        return;
    }
    let n = c.gpr.rcx;
    if !dir && n > 0 && plausible_mem(c.gpr.rdi, n.saturating_mul(size as u64)) {
        // Bulk fill (memset pattern).
        let total = (n * size as u64) as usize;
        let dst = std::slice::from_raw_parts_mut(c.gpr.rdi as *mut u8, total);
        if size == 1 {
            dst.fill(src as u8);
        } else {
            for chunk in dst.chunks_exact_mut(size as usize) {
                chunk.copy_from_slice(&src.to_le_bytes()[..size as usize]);
            }
        }
        c.gpr.rdi = c.gpr.rdi.wrapping_add(n * size as u64);
        c.gpr.rcx = 0;
        return;
    }
    while c.gpr.rcx != 0 {
        gow_store(cpu, c.gpr.rdi, src, size);
        c.gpr.rdi = c.gpr.rdi.wrapping_add(step);
        c.gpr.rcx -= 1;
    }
}

#[no_mangle]
pub unsafe extern "C" fn gow_xmm_read_u32(cpu: *mut GowCpu, reg: i32, lane: u32) -> u64 {
    let c = &*cpu;
    let w = c.xmm[reg as usize].0[lane as usize / 2];
    (w >> (32 * (lane % 2))) & 0xffff_ffff
}
#[no_mangle]
pub unsafe extern "C" fn gow_xmm_write_u32(cpu: *mut GowCpu, reg: i32, lane: u32, v: u64) {
    let c = &mut *cpu;
    let w = &mut c.xmm[reg as usize].0[lane as usize / 2];
    let sh = 32 * (lane % 2);
    *w = (*w & !(0xffff_ffffu64 << sh)) | ((v & 0xffff_ffff) << sh);
}

#[no_mangle]
pub unsafe extern "C" fn gow_xmm_unpck(cpu: *mut GowCpu, dst: i32, src: i32, elem: u32, hi: u32) {
    let c = &mut *cpu;
    let a = c.xmm[dst as usize].0;
    let b = c.xmm[src as usize].0;
    let mut out = [0u64; 2];
    for i in 0..2 {
        let ai = if hi != 0 { i + 2 } else { i };
        let av = c.xmm[dst as usize].0[ai / 2];
        let bv = b[(if hi != 0 { i + 2 } else { i }) / 2];
        let _ = (a, av, bv);
        out[i] = 0;
    }
    if elem == 8 {
        // UNPCKLPD: [a0,b0]; UNPCKHPD: [a1,b1] (64-bit lanes).
        let i = if hi != 0 { 1 } else { 0 };
        c.xmm[dst as usize].0 = [a[i], b[i]];
        return;
    }
    // For 32-bit lanes: dst = [a0,b0,a1,b1] (or a2,b2,a3,b3 for hi)
    let sel = |src: [u64; 2], lane: u32| -> u64 { (src[lane as usize / 2] >> (32 * (lane % 2))) & 0xffff_ffff };
    let base = if hi != 0 { 2 } else { 0 };
    let l0 = sel(a, base);
    let l1 = sel(b, base);
    let l2 = sel(a, base + 1);
    let l3 = sel(b, base + 1);
    out[0] = l0 | (l1 << 32);
    out[1] = l2 | (l3 << 32);
    let _ = elem;
    c.xmm[dst as usize].0 = out;
}
#[no_mangle]
pub unsafe extern "C" fn gow_xmm_punpck(cpu: *mut GowCpu, dst: i32, src: i32, _elem: u32, _hi: u32) {
    gow_xmm_unpck(cpu, dst, src, 4, _hi);
}

#[no_mangle]
pub unsafe extern "C" fn gow_xmm_shift(cpu: *mut GowCpu, dst: i32, bytes: u32, op: u32, size: u32) {
    let c = &mut *cpu;
    let mut data = [0u8; 16];
    for i in 0..16 {
        data[i] = ((c.xmm[dst as usize].0[i / 8] >> (8 * (i % 8))) & 0xff) as u8;
    }
    let mut out = [0u8; 16];
    let el = size.max(1) as usize;
    let n = (bytes as usize) * el;
    match op {
        0 => { /* psrl */
            for i in (n..16).rev() { out[i] = data[i - n]; } // byte-wise approx for sizes 1/2/4/8 below
            if el == 1 { out = [0u8;16]; for i in 0..16-n { out[i] = data[i+n]; } }
        }
        1 => { if el == 1 { out = [0u8;16]; for i in 0..16-n { out[i] = data[i+n]; } } }
        _ => {}
    }
    // Generic per-element shift for common cases
    match (op, el) {
        (0, 1) => { out = [0u8;16]; for i in 0..16 { out[i] = if i + n < 16 { data[i + n] } else { 0 }; } }
        (0, 2) => { for e in 0..8 { let v = u16::from_le_bytes([data[e*2], data[e*2+1]]); let r = if (n/2) >= 16 { 0 } else { v >> (n/2) }; out[e*2..e*2+2].copy_from_slice(&r.to_le_bytes()); } }
        (0, 4) => { for e in 0..4 { let v = u32::from_le_bytes([data[e*4],data[e*4+1],data[e*4+2],data[e*4+3]]); let r = if (n/4) >= 32 { 0 } else { v >> (n/4) }; out[e*4..e*4+4].copy_from_slice(&r.to_le_bytes()); } }
        (0, 8) => { for e in 0..2 { let off=e*8; let mut b=[0u8;8]; b.copy_from_slice(&data[off..off+8]); let v=u64::from_le_bytes(b); let r = if (n/8) >= 64 {0} else { v >> (n/8) }; out[off..off+8].copy_from_slice(&r.to_le_bytes()); } }
        (1, 2) => { for e in 0..8 { let v = u16::from_le_bytes([data[e*2], data[e*2+1]]) as i16; let r = (v >> (n/2)).min(0); let r = if (n/2) >= 16 { if v < 0 { -1i16 } else { 0 } } else { v >> (n/2) }; out[e*2..e*2+2].copy_from_slice(&r.to_le_bytes()); } }
        (1, 4) => { for e in 0..4 { let v = i32::from_le_bytes([data[e*4],data[e*4+1],data[e*4+2],data[e*4+3]]); let r = if (n/4) >= 32 { if v < 0 { -1i32 } else { 0 } } else { v >> (n/4) }; out[e*4..e*4+4].copy_from_slice(&r.to_le_bytes()); } }
        (2, 1) => { out = [0u8;16]; for i in 0..16 { out[i] = if i >= n { data[i-n] } else { 0 }; } }
        (2, 2) => { for e in 0..8 { let v = u16::from_le_bytes([data[e*2], data[e*2+1]]); let s = n/2; let r = if s >= 16 {0} else { v << s }; out[e*2..e*2+2].copy_from_slice(&r.to_le_bytes()); } }
        (2, 4) => { for e in 0..4 { let v = u32::from_le_bytes([data[e*4],data[e*4+1],data[e*4+2],data[e*4+3]]); let s = n/4; let r = if s >= 32 {0} else { v << s }; out[e*4..e*4+4].copy_from_slice(&r.to_le_bytes()); } }
        (2, 8) => { for e in 0..2 { let off=e*8; let mut b=[0u8;8]; b.copy_from_slice(&data[off..off+8]); let v=u64::from_le_bytes(b); let s=n/8; let r = if s>=64 {0} else { v << s }; out[off..off+8].copy_from_slice(&r.to_le_bytes()); } }
        _ => {}
    }
    for i in 0..2 {
        let mut b = [0u8; 8];
        b.copy_from_slice(&out[i * 8..i * 8 + 8]);
        c.xmm[dst as usize].0[i] = u64::from_le_bytes(b);
    }
}

#[no_mangle]
pub unsafe extern "C" fn gow_xmm_pshufd(cpu: *mut GowCpu, dst: i32, src: i32, imm: u32) {
    let c = &mut *cpu;
    let s = c.xmm[src as usize].0;
    let l = |i: u32| -> u64 { (s[(i as usize) / 2] >> (32 * (i % 2))) & 0xffff_ffff };
    let r0 = l(imm & 3);
    let r1 = l((imm >> 2) & 3);
    let r2 = l((imm >> 4) & 3);
    let r3 = l((imm >> 6) & 3);
    c.xmm[dst as usize].0[0] = r0 | (r1 << 32);
    c.xmm[dst as usize].0[1] = r2 | (r3 << 32);
}

#[no_mangle]
pub unsafe extern "C" fn gow_xmm_pmovmskb(cpu: *mut GowCpu, dst: i32, src: i32) {
    let c = &mut *cpu;
    let s = c.xmm[src as usize].0;
    let mut m = 0u64;
    for i in 0..16 {
        let byte = (s[i / 8] >> (8 * (i % 8))) & 0xff;
        if byte & 0x80 != 0 { m |= 1 << i; }
    }
    run_write_gpr(c, dst as usize, m);
}
unsafe fn run_write_gpr(c: &mut GowCpu, idx: usize, v: u64) {
    match idx { 0=>c.gpr.rax=v,1=>c.gpr.rcx=v,2=>c.gpr.rdx=v,3=>c.gpr.rbx=v,4=>c.gpr.rsp=v,5=>c.gpr.rbp=v,6=>c.gpr.rsi=v,7=>c.gpr.rdi=v,8=>c.gpr.r8=v,9=>c.gpr.r9=v,10=>c.gpr.r10=v,11=>c.gpr.r11=v,12=>c.gpr.r12=v,13=>c.gpr.r13=v,14=>c.gpr.r14=v,15=>c.gpr.r15=v,_=>{} }
}

#[no_mangle]
pub unsafe extern "C" fn gow_imul64(cpu: *mut GowCpu, a: u64, b: u64, size_bits: u32) -> u64 {
    let bits = size_bits.clamp(8, 64);
    let mask = if bits == 64 { u64::MAX } else { (1u64 << bits) - 1 };
    let r = a.wrapping_mul(b) & mask;
    let c = &mut *cpu;
    c.flags &= !(CF | OF);
    // OF/CF set if the product does not fit in the destination width (signed).
    let sa = if bits == 64 { a as i64 } else { ((a << (64 - bits)) as i64) >> (64 - bits) };
    let sb = if bits == 64 { b as i64 } else { ((b << (64 - bits)) as i64) >> (64 - bits) };
    let p = (sa as i128) * (sb as i128);
    let lo = if bits == 64 { r as i64 } else { ((r << (64 - bits)) as i64) >> (64 - bits) };
    if p != lo as i128 { c.flags |= CF | OF; }
    r
}

#[no_mangle]
pub unsafe extern "C" fn gow_mul_rax_rdx(cpu: *mut GowCpu, b: u64, size_bits: u32) {
    let c = &mut *cpu;
    let bits = size_bits.clamp(8, 64);
    let mask = if bits == 64 { u64::MAX } else { (1u64 << bits) - 1 };
    let p = ((c.gpr.rax & mask) as u128) * ((b & mask) as u128);
    if bits == 8 {
        c.gpr.rax = (c.gpr.rax & !0xffff) | ((p as u64) & 0xffff);
    } else {
        // 32-bit form writes EDX:EAX and zeroes the upper halves.
        c.gpr.rax = (p as u64) & mask;
        c.gpr.rdx = ((p >> bits) as u64) & mask;
    }
    c.flags &= !(CF | OF);
    if c.gpr.rdx != 0 && bits != 8 || bits == 8 && (p >> 8) != 0 { c.flags |= CF | OF; }
}

/// One-operand IMUL: RDX:RAX = RAX * operand (signed). The lifter used to
/// emit `operand * 0` into the operand register for this form.
#[no_mangle]
pub unsafe extern "C" fn gow_imul_rax_rdx(cpu: *mut GowCpu, b: u64, size_bits: u32) {
    let c = &mut *cpu;
    let bits = size_bits.clamp(8, 64);
    let sext = |v: u64| -> i128 {
        if bits == 64 { v as i64 as i128 }
        else { (((v << (64 - bits)) as i64) >> (64 - bits)) as i128 }
    };
    let p = sext(c.gpr.rax) * sext(b);
    if bits == 8 {
        c.gpr.rax = (c.gpr.rax & !0xffff) | ((p as u64) & 0xffff);
    } else {
        // 32-bit form: EDX:EAX = product, upper halves zeroed. Writing the
        // full sign-extended i128 into RAX/RDX broke MSVC magic-number
        // modulo ((ctx+1) % 20 in f_b33f50 read EDX as garbage, ctx
        // became 20, queue index out of range, main spun in the queue).
        let mask = if bits == 64 { u64::MAX } else { (1u64 << bits) - 1 };
        c.gpr.rax = (p as u64) & mask;
        c.gpr.rdx = ((p >> bits) as u64) & mask;
    }
    c.flags &= !(CF | OF);
    let lo = sext(p as u64);
    if p != lo { c.flags |= CF | OF; }
}

#[no_mangle]
pub unsafe extern "C" fn gow_div_rax_rdx(cpu: *mut GowCpu, b: u64, size_bits: u32, signed_: u32) {
    let c = &mut *cpu;
    let bits = size_bits.clamp(8, 64);
    let mask = if bits == 64 { u64::MAX } else { (1u64 << bits) - 1 };
    if bits == 8 {
        let num = (c.gpr.rax & 0xffff) as i64;
        if signed_ != 0 {
            let d = b as i8 as i64;
            if d != 0 {
                let q = num as i16 as i64 / d;
                let r = num as i16 as i64 % d;
                c.gpr.rax = (c.gpr.rax & !0xffff) | ((q as u64 & 0xff) | ((r as u64 & 0xff) << 8));
            }
        } else if (b & 0xff) != 0 {
            let d = (b & 0xff) as i64;
            c.gpr.rax = (c.gpr.rax & !0xffff) | (((num / d) as u64 & 0xff) | (((num % d) as u64 & 0xff) << 8));
        }
        return;
    }
    if signed_ != 0 {
        let sext = |v: u64| -> i128 {
            if bits == 64 { v as i64 as i128 }
            else { (((v << (64 - bits)) as i64) >> (64 - bits)) as i128 }
        };
        let num = (sext(c.gpr.rdx) << bits) | ((c.gpr.rax & mask) as i128);
        let d = sext(b);
        if d != 0 {
            c.gpr.rax = ((num / d) as u64) & mask;
            c.gpr.rdx = ((num % d) as u64) & mask;
        } else { c.gpr.rax = 0; c.gpr.rdx = 0; }
    } else {
        let num = (((c.gpr.rdx & mask) as u128) << bits) | (c.gpr.rax & mask) as u128;
        let d = (b & mask) as u128;
        if d != 0 {
            c.gpr.rax = ((num / d) as u64) & mask;
            c.gpr.rdx = ((num % d) as u64) & mask;
        } else { c.gpr.rax = 0; c.gpr.rdx = 0; }
    }
}

#[no_mangle]
pub unsafe extern "C" fn gow_div_sse(cpu: *mut GowCpu, a: i64, b: i64) -> i64 {
    let _ = cpu;
    if b == 0 { 0 } else { a / b }
}

#[no_mangle]
pub unsafe extern "C" fn gow_popfq(cpu: *mut GowCpu) -> u64 {
    let c = &mut *cpu;
    c.flags
}
#[no_mangle]
pub unsafe extern "C" fn gow_pushfq(cpu: *mut GowCpu) {
    let _ = cpu;
}

/// Lahf/Sahf: flags <-> AH.
#[no_mangle]
pub unsafe extern "C" fn gow_lahf(cpu: *mut GowCpu) {
    let c = &mut *cpu;
    let f = c.flags;
    let ah = ((f & 0x1) as u64)
        | (((f >> 2) & 1) << 2)
        | (((f >> 4) & 1) << 4)
        | (((f >> 6) & 1) << 6)
        | (((f >> 7) & 1) << 7)
        | 0x02;
    c.gpr.rax = (c.gpr.rax & !0xff00) | (ah << 8);
}
#[no_mangle]
pub unsafe extern "C" fn gow_sahf(cpu: *mut GowCpu) {
    let c = &mut *cpu;
    let ah = (c.gpr.rax >> 8) & 0xff;
    let mut f = c.flags;
    f = (f & !(CF | PF | AF | ZF | SF))
        | ((ah & 0x01) << 0)
        | ((ah & 0x04) >> 2 << 2)
        | ((ah & 0x10) >> 4 << 4)
        | ((ah & 0x40) >> 6 << 6)
        | ((ah & 0x80) >> 7 << 7);
    c.flags = f;
}
#[no_mangle]
pub unsafe extern "C" fn gow_cpuid(cpu: *mut GowCpu) {
    let c = &mut *cpu;
    match c.gpr.rax as u32 {
        0 => { c.gpr.rax = 0x16; c.gpr.rbx = 0x756e6547; c.gpr.rdx = 0x49656e69; c.gpr.rcx = 0x6c65746e; }
        1 => { c.gpr.rax = 0x000906e9; c.gpr.rbx = 0; c.gpr.rcx = 0x7ffafbff; c.gpr.rdx = 0x1f8bfbff; }
        7 => { c.gpr.rax = 0; c.gpr.rbx = 0x00000209; c.gpr.rcx = 0; c.gpr.rdx = 0; }
        _ => { c.gpr.rax = 0; c.gpr.rbx = 0; c.gpr.rcx = 0; c.gpr.rdx = 0; }
    }
}

// ---------------------------------------------------------------------------
// Additional SSE helpers
// ---------------------------------------------------------------------------

macro_rules! lanes32 {
    ($v:expr) => { [$v[0] as u32, ($v[0]>>32) as u32, $v[1] as u32, ($v[1]>>32) as u32] };
}

#[no_mangle]
pub unsafe extern "C" fn gow_xmm_pandn(cpu: *mut GowCpu, dst: i32, src: i32) {
    let c = &mut *cpu;
    let b = c.xmm[src as usize].0;
    let a = &mut c.xmm[dst as usize].0;
    a[0] = (!a[0]) & b[0];
    a[1] = (!a[1]) & b[1];
}

#[no_mangle]
pub unsafe extern "C" fn gow_xmm_pcmpgt(cpu: *mut GowCpu, dst: i32, src: i32, size: u32) {
    let c = &mut *cpu;
    let b = c.xmm[src as usize].0;
    let a = &mut c.xmm[dst as usize].0;
    if size == 4 {
        let (x, y) = (lanes32!(*a), lanes32!(b));
        let mut out = [0u64; 2];
        let mut lo = [0u64; 4];
        for i in 0..4 { lo[i] = if (x[i] as i32) > (y[i] as i32) { 0xffff_ffff } else { 0 }; }
        out[0] = lo[0] | (lo[1] << 32); out[1] = lo[2] | (lo[3] << 32);
        *a = out;
    } else if size == 1 {
        for w in 0..2 {
            let xb = a[w].to_le_bytes(); let yb = b[w].to_le_bytes();
            let mut o = [0u8; 8];
            for e in 0..8 { o[e] = if (xb[e] as i8) > (yb[e] as i8) { 0xff } else { 0 }; }
            a[w] = u64::from_le_bytes(o);
        }
    } else if size == 2 {
        let mut out = [0u64; 2];
        for w in 0..2 {
            let xb = a[w].to_le_bytes(); let yb = b[w].to_le_bytes();
            let mut o = [0u8; 8];
            for e in 0..4 {
                let x = i16::from_le_bytes([xb[e*2], xb[e*2+1]]);
                let y = i16::from_le_bytes([yb[e*2], yb[e*2+1]]);
                let r: u16 = if x > y { 0xffff } else { 0 };
                o[e*2..e*2+2].copy_from_slice(&r.to_le_bytes());
            }
            out[w] = u64::from_le_bytes(o);
        }
        *a = out;
    }
}

#[no_mangle]
pub unsafe extern "C" fn gow_xmm_pmax(cpu: *mut GowCpu, dst: i32, src: i32, size: u32, signed_: u32) {
    let c = &mut *cpu;
    let b = c.xmm[src as usize].0;
    let a = &mut c.xmm[dst as usize].0;
    if size == 1 {
        let (x, y) = (a[0].to_le_bytes(), b[0].to_le_bytes());
        let (x1, y1) = (a[1].to_le_bytes(), b[1].to_le_bytes());
        let mut o = [0u8; 8]; let mut o1 = [0u8; 8];
        for i in 0..8 {
            o[i] = if signed_ != 0 { (x[i] as i8).max(y[i] as i8) as u8 } else { x[i].max(y[i]) };
            o1[i] = if signed_ != 0 { (x1[i] as i8).max(y1[i] as i8) as u8 } else { x1[i].max(y1[i]) };
        }
        a[0] = u64::from_le_bytes(o); a[1] = u64::from_le_bytes(o1);
    } else if size == 4 {
        let (x, y) = (lanes32!(*a), lanes32!(b));
        let mut lo = [0u64; 4];
        for i in 0..4 { lo[i] = if signed_ != 0 { (x[i] as i32).max(y[i] as i32) as u32 as u64 } else { x[i].max(y[i]) as u64 }; }
        a[0] = lo[0] | (lo[1] << 32); a[1] = lo[2] | (lo[3] << 32);
    }
}

#[no_mangle]
pub unsafe extern "C" fn gow_xmm_arith_pd(cpu: *mut GowCpu, dst: i32, src: i32, op: u32) {
    let c = &mut *cpu;
    let b = c.xmm[src as usize].0;
    let a = &mut c.xmm[dst as usize].0;
    let mut out = [0u64; 2];
    for i in 0..2 {
        let x = f64::from_bits(a[i]);
        let y = f64::from_bits(b[i]);
        let r = match op { 0 => x + y, 1 => x - y, 2 => x * y, 3 => x / y, _ => x };
        out[i] = r.to_bits();
    }
    *a = out;
}

#[no_mangle]
pub unsafe extern "C" fn gow_xmm_arith_sd(cpu: *mut GowCpu, dst: i32, src: i32, op: u32) {
    let c = &mut *cpu;
    let b = c.xmm[src as usize].0[0];
    {
        let a = &mut c.xmm[dst as usize].0;
        let x = f64::from_bits(a[0]);
        let y = f64::from_bits(b);
        let r = match op { 0 => x + y, 1 => x - y, 2 => x * y, 3 => x / y, _ => x };
        a[0] = r.to_bits();
    }
}

#[no_mangle]
pub unsafe extern "C" fn gow_xmm_sqrt(cpu: *mut GowCpu, dst: i32, src: i32, is_double: u32, scalar: u32) {
    // dst = sqrt(src); scalar forms preserve dst high lanes. Old helper
    // ignored src entirely and operated on the stale dst (7,936 sites).
    let c = &mut *cpu;
    let b = c.xmm[src as usize].0;
    let a = &mut c.xmm[dst as usize].0;
    if is_double != 0 {
        for i in 0..(if scalar != 0 { 1 } else { 2 }) { a[i] = f64::from_bits(b[i]).sqrt().to_bits(); }
    } else {
        let lanes = lanes32!(b);
        let old = lanes32!(*a);
        let mut out = [old[0] as u64, old[1] as u64, old[2] as u64, old[3] as u64];
        for i in 0..(if scalar != 0 { 1 } else { 4 }) { out[i] = f32::from_bits(lanes[i]).sqrt().to_bits() as u64; }
        a[0] = out[0] | (out[1] << 32); a[1] = out[2] | (out[3] << 32);
    }
}

#[no_mangle]
pub unsafe extern "C" fn gow_xmm_rsqrt(cpu: *mut GowCpu, dst: i32, src: i32) {
    let c = &mut *cpu;
    let lanes = lanes32!(c.xmm[src as usize].0);
    let mut o = [0u64; 4];
    for i in 0..4 { o[i] = (1.0f32 / (f32::from_bits(lanes[i])).sqrt()).to_bits() as u64; }
    c.xmm[dst as usize].0[0] = o[0] | (o[1] << 32);
    c.xmm[dst as usize].0[1] = o[2] | (o[3] << 32);
}
#[no_mangle]
pub unsafe extern "C" fn gow_xmm_rcp(cpu: *mut GowCpu, dst: i32, src: i32) {
    let c = &mut *cpu;
    let lanes = lanes32!(c.xmm[src as usize].0);
    let mut o = [0u64; 4];
    for i in 0..4 { o[i] = (1.0f32 / f32::from_bits(lanes[i])).to_bits() as u64; }
    c.xmm[dst as usize].0[0] = o[0] | (o[1] << 32);
    c.xmm[dst as usize].0[1] = o[2] | (o[3] << 32);
}

#[no_mangle]
pub unsafe extern "C" fn gow_xmm_minmax(cpu: *mut GowCpu, dst: i32, src: i32, max: u32, mode: u32) {
    let c = &mut *cpu;
    let b = c.xmm[src as usize].0;
    let a = &mut c.xmm[dst as usize].0;
    match mode {
        0 => {
            let (x, y) = (lanes32!(*a), lanes32!(b));
            let mut o = [0u64; 4];
            for i in 0..4 {
                let (p, q) = (f32::from_bits(x[i]), f32::from_bits(y[i]));
                o[i] = (if max != 0 { if p > q { p } else { q } } else { if p < q { p } else { q } }).to_bits() as u64;
            }
            a[0] = o[0] | (o[1] << 32); a[1] = o[2] | (o[3] << 32);
        }
        1 => {
            let (p, q) = (f32::from_bits(a[0] as u32), f32::from_bits(b[0] as u32));
            let r = if max != 0 { if p > q { p } else { q } } else { if p < q { p } else { q } };
            a[0] = (a[0] & 0xffff_ffff_0000_0000) | r.to_bits() as u64;
        }
        _ => {
            if mode == 3 {
                // packed double (minpd/maxpd)
                let mut o = [0u64; 2];
                for i in 0..2 {
                    let p = f64::from_bits(a[i]);
                    let q = f64::from_bits(b[i]);
                    o[i] = (if max != 0 { if p > q { p } else { q } } else { if p < q { p } else { q } }).to_bits();
                }
                *a = o;
            } else {
                let (p, q) = (f64::from_bits(a[0]), f64::from_bits(b[0]));
                a[0] = (if max != 0 { if p > q { p } else { q } } else { if p < q { p } else { q } }).to_bits();
            }
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn gow_xmm_movhl(cpu: *mut GowCpu, dst: i32, src: i32) {
    let c = &mut *cpu;
    let s = c.xmm[src as usize].0[1];
    c.xmm[dst as usize].0[0] = s;
}
#[no_mangle]
pub unsafe extern "C" fn gow_xmm_movlh(cpu: *mut GowCpu, dst: i32, src: i32) {
    let c = &mut *cpu;
    let s = c.xmm[src as usize].0[0];
    c.xmm[dst as usize].0[1] = s;
}

fn shufps_lanes(a: [u64; 2], b: [u64; 2], imm: u32) -> [u64; 2] {
    // SHUFPS: lanes 0,1 select from dst, lanes 2,3 select from src.
    // The old pick() took all four from dst when dst != src.
    let x = lanes32!(a);
    let y = lanes32!(b);
    let r0 = x[(imm & 3) as usize] as u64;
    let r1 = x[((imm >> 2) & 3) as usize] as u64;
    let r2 = y[((imm >> 4) & 3) as usize] as u64;
    let r3 = y[((imm >> 6) & 3) as usize] as u64;
    [r0 | (r1 << 32), r2 | (r3 << 32)]
}

#[no_mangle]
pub unsafe extern "C" fn gow_xmm_shufps(cpu: *mut GowCpu, dst: i32, src: i32, imm: u32) {
    let c = &mut *cpu;
    let a = c.xmm[dst as usize].0;
    let b = c.xmm[src as usize].0;
    c.xmm[dst as usize].0 = shufps_lanes(a, b, imm);
}
#[no_mangle]
pub unsafe extern "C" fn gow_xmm_shufpd(cpu: *mut GowCpu, dst: i32, src: i32, imm: u32) {
    let c = &mut *cpu;
    let a = c.xmm[dst as usize].0;
    let b = c.xmm[src as usize].0;
    let r0 = if imm & 1 == 0 { a[0] } else { a[1] };
    let r1 = if imm & 2 == 0 { b[0] } else { b[1] };
    c.xmm[dst as usize].0 = [r0, r1];
}

#[no_mangle]
pub unsafe extern "C" fn gow_xmm_movmsk(cpu: *mut GowCpu, dst: i32, src: i32) {
    let c = &mut *cpu;
    let a = c.xmm[src as usize].0;
    let lanes = lanes32!(a);
    let mut m = 0u64;
    for i in 0..4 { if lanes[i] & 0x8000_0000 != 0 { m |= 1 << i; } }
    run_write_gpr(c, dst as usize, m);
}


// ---------------------------------------------------------------------------
// SSE compare / convert / movd etc.
// ---------------------------------------------------------------------------

/// COMISS/COMISD/UCOMISS/UCOMISD: set ZF/PF/CF from unordered/equal/less.
#[no_mangle]
pub unsafe extern "C" fn gow_xmm_comis(cpu: *mut GowCpu, dst: i32, src: i32, is_double: u32) {
    let c = &mut *cpu;
    let (a, b) = if is_double != 0 {
        (f64::from_bits(c.xmm[dst as usize].0[0]), f64::from_bits(c.xmm[src as usize].0[0]))
    } else {
        (f32::from_bits(c.xmm[dst as usize].0[0] as u32) as f64, f32::from_bits(c.xmm[src as usize].0[0] as u32) as f64)
    };
    let mut f = c.flags & !(CF | PF | ZF | OF | SF | AF);
    if a.is_nan() || b.is_nan() {
        f |= CF | PF | ZF;
    } else if a == b {
        f |= ZF;
    } else if a < b {
        f |= CF;
    }
    c.flags = f;
}

/// CMPccPS/SS/PD/SD: pred = 0 EQ,1 LT,2 LE,3 UNORD,4 NEQ,5 NLT,6 NLE,7 ORD
#[no_mangle]
pub unsafe extern "C" fn gow_xmm_cmpps(cpu: *mut GowCpu, dst: i32, src: i32, pred: u32, kind: u32) {
    // kind: 0=ps 1=ss 2=pd 3=sd
    let c = &mut *cpu;
    let b = c.xmm[src as usize].0;
    let a = &mut c.xmm[dst as usize].0;
    let cmp = |x: f64, y: f64| -> bool {
        match pred {
            0 => x == y, 1 => x < y, 2 => x <= y, 3 => x.is_nan() || y.is_nan(),
            4 => x != y, 5 => !(x < y), 6 => !(x <= y), 7 => !(x.is_nan() || y.is_nan()),
            _ => false,
        }
    };
    match kind {
        0 => { let x = lanes32!(*a); let y = lanes32!(b); let mut o = [0u64;4];
               for i in 0..4 { o[i] = if cmp(f32::from_bits(x[i]) as f64, f32::from_bits(y[i]) as f64) {0xffff_ffff} else {0}; }
               a[0] = o[0] | (o[1]<<32); a[1] = o[2] | (o[3]<<32); }
        1 => { let x = f32::from_bits(a[0] as u32); let y = f32::from_bits(b[0] as u32);
               let r: u64 = if cmp(x as f64, y as f64) {0xffff_ffff} else {0};
               a[0] = (a[0] & 0xffff_ffff_0000_0000) | r; }
        2 => { let mut o = [0u64;2];
               for i in 0..2 { o[i] = if cmp(f64::from_bits(a[i]), f64::from_bits(b[i])) {u64::MAX} else {0}; }
               *a = o; }
        _ => { let x = f64::from_bits(a[0]); let y = f64::from_bits(b[0]);
               a[0] = if cmp(x, y) {u64::MAX} else {0}; }
    }
}

#[no_mangle]
pub unsafe extern "C" fn gow_xmm_andn(cpu: *mut GowCpu, dst: i32, src: i32) {
    let c = &mut *cpu;
    let b = c.xmm[src as usize].0;
    let a = &mut c.xmm[dst as usize].0;
    a[0] = (!a[0]) & b[0];
    a[1] = (!a[1]) & b[1];
}

/// movd/movq between GPR and XMM. dir=0: GPR->XMM, 1: XMM->GPR.
#[no_mangle]
pub unsafe extern "C" fn gow_xmm_movd(cpu: *mut GowCpu, xreg: i32, dir: u32, movq: u32) {
    let c = &mut *cpu;
    let mask = if movq != 0 { u64::MAX } else { 0xffff_ffff };
    if dir == 0 {
        let v = c.gpr.rax; // unused; value passed via store below
        let _ = v;
    }
    let _ = mask;
    // implemented through the two dedicated helpers below
    let _ = (c, xreg);
}
#[no_mangle]
pub unsafe extern "C" fn gow_xmm_from_gpr(cpu: *mut GowCpu, xreg: i32, val: u64, movq: u32) {
    let c = &mut *cpu;
    // MOVD/MOVQ to XMM zero the upper bits.
    if movq != 0 { c.xmm[xreg as usize].0 = [val, 0]; }
    else { c.xmm[xreg as usize].0 = [val & 0xffff_ffff, 0]; }
}
#[no_mangle]
pub unsafe extern "C" fn gow_xmm_to_gpr(cpu: *mut GowCpu, xreg: i32, movq: u32, dst_idx: u32) {
    let c = &mut *cpu;
    let v = if movq != 0 { c.xmm[xreg as usize].0[0] } else { c.xmm[xreg as usize].0[0] & 0xffff_ffff };
    run_write_gpr_w(c, dst_idx, v, movq);
}
unsafe fn run_write_gpr_w(c: &mut GowCpu, idx: u32, v: u64, w64: u32) {
    let vv = if w64 != 0 { v } else { v & 0xffff_ffff };
    match idx { 0=>c.gpr.rax=vv,1=>c.gpr.rcx=vv,2=>c.gpr.rdx=vv,3=>c.gpr.rbx=vv,4=>c.gpr.rsp=vv,5=>c.gpr.rbp=vv,6=>c.gpr.rsi=vv,7=>c.gpr.rdi=vv,8=>c.gpr.r8=vv,9=>c.gpr.r9=vv,10=>c.gpr.r10=vv,11=>c.gpr.r11=vv,12=>c.gpr.r12=vv,13=>c.gpr.r13=vv,14=>c.gpr.r14=vv,15=>c.gpr.r15=vv,_=>{} }
}

/// Conversions from an XMM source.
/// op: 0=cvtdq2ps 1=cvtdq2pd 2=cvtpd2ps 3=cvtps2pd 4=cvtss2sd 5=cvtsd2ss
#[no_mangle]
pub unsafe extern "C" fn gow_xmm_cvt_xx(cpu: *mut GowCpu, dst: i32, src: i32, op: u32) {
    let c = &mut *cpu;
    let b = c.xmm[src as usize].0;
    let a = &mut c.xmm[dst as usize].0;
    match op {
        0 => { let x = lanes32!(b); let mut o=[0u64;4]; for i in 0..4 { o[i]=(x[i] as i32 as f32).to_bits() as u64; } a[0]=o[0]|(o[1]<<32); a[1]=o[2]|(o[3]<<32); }
        1 => { let x = lanes32!(b); a[0]=(x[0] as i32 as f64).to_bits(); a[1]=(x[1] as i32 as f64).to_bits(); }
        2 => { a[0]=((f64::from_bits(b[0]) as f32).to_bits() as u64)|(((f64::from_bits(b[1]) as f32).to_bits() as u64)<<32); a[1]=0; }
        3 => { let x = lanes32!(b); a[0]=(f32::from_bits(x[0]) as f64).to_bits(); a[1]=(f32::from_bits(x[1]) as f64).to_bits(); }
        4 => { a[0]=(f32::from_bits(b[0] as u32) as f64).to_bits(); }
        5 => { a[0]=(a[0] & 0xffff_ffff_0000_0000)|((f64::from_bits(b[0]) as f32).to_bits() as u64); }
        6 | 7 => { let x = lanes32!(b); let mut o=[0u64;4]; for i in 0..4 { let f=f32::from_bits(x[i]) as f64; let v= if op==7 {f.trunc()} else {f.round_ties_even()}; o[i]= if v.is_nan() || v >= 2147483648.0 || v < -2147483648.0 {0x8000_0000} else {(v as i32) as u32 as u64}; } a[0]=o[0]|(o[1]<<32); a[1]=o[2]|(o[3]<<32); }
        8 | 9 => { let mut o=[0u64;4]; for i in 0..2 { let f=f64::from_bits(b[i]); let v= if op==9 {f.trunc()} else {f.round_ties_even()}; o[i]= if v.is_nan() || v >= 2147483648.0 || v < -2147483648.0 {0x8000_0000} else {(v as i32) as u32 as u64}; } a[0]=o[0]|(o[1]<<32); a[1]=0; }
        _ => {}
    }
}

/// GPR/mem -> XMM: op 0=cvtsi2ss 1=cvtsi2sd
#[no_mangle]
pub unsafe extern "C" fn gow_xmm_cvt_g2x(cpu: *mut GowCpu, dst: i32, op: u32, val: u64, width: u32) {
    let c = &mut *cpu;
    let a = &mut c.xmm[dst as usize].0;
    let v: i64 = if width == 32 { val as u32 as i32 as i64 } else { val as i64 };
    match op {
        0 => { a[0] = (a[0] & 0xffff_ffff_0000_0000) | ((v as f32).to_bits() as u64); }
        1 => { a[0] = (v as f64).to_bits(); }
        _ => {}
    }
}

/// XMM -> GPR: op 0=cvtss2si 1=cvtsd2si 2=cvttss2si 3=cvttsd2si
#[no_mangle]
pub unsafe extern "C" fn gow_xmm_cvt_x2g(cpu: *mut GowCpu, src: i32, op: u32, width: u32) -> u64 {
    // Nearest-even for cvt, trunc for cvtt; NaN/overflow -> indefinite
    // 0x8000.. at dest width; r32 dest zero-extends.
    let c = &*cpu;
    let v = c.xmm[src as usize].0[0];
    let x = match op {
        0 => (f32::from_bits(v as u32) as f64).round_ties_even(),
        1 => f64::from_bits(v).round_ties_even(),
        2 => (f32::from_bits(v as u32) as f64).trunc(),
        3 => f64::from_bits(v).trunc(),
        _ => 0.0,
    };
    if width == 32 {
        if x.is_nan() || x >= 2147483648.0 || x < -2147483648.0 { 0x8000_0000 }
        else { (x as i32) as u32 as u64 }
    } else if x.is_nan() || x >= 9223372036854775808.0 || x < -9223372036854775808.0 {
        0x8000_0000_0000_0000
    } else { (x as i64) as u64 }
}


#[no_mangle]
pub unsafe extern "C" fn gow_xmm_to_gpr_val(cpu: *mut GowCpu, dst: i32, v: u64) {
    run_write_gpr_w(&mut *cpu, dst as u32, v, 0);
}
#[no_mangle]
pub unsafe extern "C" fn gow_xmm_lane0(cpu: *mut GowCpu, reg: i32) -> u64 {
    (*cpu).xmm[reg as usize].0[0]
}
#[no_mangle]
pub unsafe extern "C" fn gow_xmm_lane1(cpu: *mut GowCpu, reg: i32) -> u64 {
    (*cpu).xmm[reg as usize].0[1]
}
#[no_mangle]
pub unsafe extern "C" fn gow_xmm_movd_reg(cpu: *mut GowCpu, dst: i32, src: i32, movq: u32) {
    let c = &mut *cpu;
    if movq != 0 { c.xmm[dst as usize].0 = [c.xmm[src as usize].0[0], 0]; }
    else { c.xmm[dst as usize].0 = [c.xmm[src as usize].0[0] & 0xffff_ffff, 0]; }
}

fn movmsk_ps(v: [u64; 2]) -> u64 {
    // MOVMSKPS: sign bits of all four f32 lanes. The old 2-lane version
    // could never return 0xf, so `cmp eax,0xf` guards (e.g. the radius
    // bypass in f_156370) always fell through to the distance path.
    let lanes = lanes32!(v);
    let mut m = 0u64;
    for i in 0..4 { if lanes[i] & 0x8000_0000 != 0 { m |= 1 << i; } }
    m
}

#[no_mangle]
pub unsafe extern "C" fn gow_xmm_movmsk_val(cpu: *mut GowCpu, src: i32) -> u64 {
    movmsk_ps((*cpu).xmm[src as usize].0)
}

fn movmsk_pd(v: [u64; 2]) -> u64 {
    // MOVMSKPD: sign bits of the two f64 lanes.
    ((v[0] >> 63) & 1) | (((v[1] >> 63) & 1) << 1)
}

#[no_mangle]
pub unsafe extern "C" fn gow_xmm_movmsk_pd_val(cpu: *mut GowCpu, src: i32) -> u64 {
    movmsk_pd((*cpu).xmm[src as usize].0)
}

#[no_mangle]
pub unsafe extern "C" fn gow_ldmxcsr(cpu: *mut GowCpu, addr: u64) {
    if !plausible_mem(addr, 4) {
        crate::glog!("[gow.badload] ldmxcsr addr=0x{addr:x} rva=0x{:x}",
            (*cpu).rip.wrapping_sub((*cpu).image_base));
        return;
    }
    (*cpu).mxcsr = *(addr as *const u32);
}
#[no_mangle]
pub unsafe extern "C" fn gow_stmxcsr(cpu: *mut GowCpu, addr: u64) {
    if !plausible_mem(addr, 4) {
        crate::glog!("[gow.badstore] stmxcsr addr=0x{addr:x} rva=0x{:x}",
            (*cpu).rip.wrapping_sub((*cpu).image_base));
        return;
    }
    *(addr as *mut u32) = (*cpu).mxcsr;
}

#[no_mangle]
pub unsafe extern "C" fn gow_movs(cpu: *mut GowCpu, size: u32, rep: u32) {
    let c = &mut *cpu;
    let dir = c.flags & DF != 0;
    let step = (size as u64) * if dir { u64::MAX } else { 1 };
    if rep == 0 {
        let v = gow_load(cpu, c.gpr.rsi, size);
        gow_store(cpu, c.gpr.rdi, v, size);
        c.gpr.rsi = c.gpr.rsi.wrapping_add(step);
        c.gpr.rdi = c.gpr.rdi.wrapping_add(step);
        return;
    }
    let n = c.gpr.rcx;
    if !dir && n > 0 {
        let total = n.saturating_mul(size as u64);
        if plausible_mem(c.gpr.rsi, total) && plausible_mem(c.gpr.rdi, total) {
            std::ptr::copy(c.gpr.rsi as *const u8, c.gpr.rdi as *mut u8, total as usize);
            c.gpr.rsi = c.gpr.rsi.wrapping_add(total);
            c.gpr.rdi = c.gpr.rdi.wrapping_add(total);
            c.gpr.rcx = 0;
            return;
        }
    }
    while c.gpr.rcx != 0 {
        let v = gow_load(cpu, c.gpr.rsi, size);
        gow_store(cpu, c.gpr.rdi, v, size);
        c.gpr.rsi = c.gpr.rsi.wrapping_add(step);
        c.gpr.rdi = c.gpr.rdi.wrapping_add(step);
        c.gpr.rcx -= 1;
    }
}
#[no_mangle]
pub unsafe extern "C" fn gow_lods(cpu: *mut GowCpu, size: u32, rep: u32) {
    let c = &mut *cpu;
    let dir = c.flags & DF != 0;
    let step = (size as u64) * if dir { u64::MAX } else { 1 };
    let mask = if size == 8 { u64::MAX } else { (1u64 << (size*8)) - 1 };
    if rep == 0 {
        let v = gow_load(cpu, c.gpr.rsi, size);
        c.gpr.rax = (c.gpr.rax & !mask) | (v & mask);
        c.gpr.rsi = c.gpr.rsi.wrapping_add(step);
        return;
    }
    while c.gpr.rcx != 0 {
        let v = gow_load(cpu, c.gpr.rsi, size);
        c.gpr.rax = (c.gpr.rax & !mask) | (v & mask);
        c.gpr.rsi = c.gpr.rsi.wrapping_add(step);
        c.gpr.rcx -= 1;
    }
}
#[no_mangle]
pub unsafe extern "C" fn gow_scas(cpu: *mut GowCpu, size: u32, rep: u32) {
    let c = &mut *cpu;
    let dir = c.flags & DF != 0;
    let step = (size as u64) * if dir { u64::MAX } else { 1 };
    loop {
        if rep != 0 && c.gpr.rcx == 0 { break; }
        let v = gow_load(cpu, c.gpr.rdi, size);
        let a = if size == 8 { c.gpr.rax } else { c.gpr.rax & ((1u64 << (size*8)) - 1) };
        gow_sub64(cpu, a, v, size * 8);
        c.gpr.rdi = c.gpr.rdi.wrapping_add(step);
        if rep == 0 { break; }
        c.gpr.rcx -= 1;
        let zf = c.flags & ZF != 0;
        if (rep == 1 && !zf) || (rep == 2 && zf) { break; }
    }
}
#[no_mangle]
pub unsafe extern "C" fn gow_cmps(cpu: *mut GowCpu, size: u32, rep: u32) {
    let c = &mut *cpu;
    let dir = c.flags & DF != 0;
    let step = (size as u64) * if dir { u64::MAX } else { 1 };
    loop {
        if rep != 0 && c.gpr.rcx == 0 { break; }
        let a = gow_load(cpu, c.gpr.rsi, size);
        let b = gow_load(cpu, c.gpr.rdi, size);
        gow_sub64(cpu, a, b, size * 8);
        c.gpr.rsi = c.gpr.rsi.wrapping_add(step);
        c.gpr.rdi = c.gpr.rdi.wrapping_add(step);
        if rep == 0 { break; }
        c.gpr.rcx -= 1;
        let zf = c.flags & ZF != 0;
        if (rep == 1 && !zf) || (rep == 2 && zf) { break; }
    }
}

/// The CPU the background sampler thread reads (set once, never cleared).
static SAMPLER_CPU: AtomicUsize = AtomicUsize::new(0);

/// Every CPU currently inside an outermost gow_run (main, guest threads,
/// fibers), for GOW_CPUSAMPLE. The sampler holds this lock while reading
/// rips, and gow_run unregisters under the same lock before its CPU can be
/// freed, so the sampler never dereferences a dead CPU.
fn cpu_registry() -> &'static Mutex<Vec<usize>> {
    static R: OnceLock<Mutex<Vec<usize>>> = OnceLock::new();
    R.get_or_init(|| Mutex::new(Vec::new()))
}
fn cpu_register(cpu: *mut GowCpu) {
    let mut g = cpu_registry().lock().unwrap();
    if !g.contains(&(cpu as usize)) { g.push(cpu as usize); }
}
fn cpu_unregister(cpu: *mut GowCpu) {
    cpu_registry().lock().unwrap().retain(|&a| a != cpu as usize);
}

/// Whether `cpu` is the one the background sampler keeps reading after the
/// entry point returns. The JNI layer leaks that CPU (one per process) instead
/// of freeing memory the sampler still touches.
pub fn is_sampler_cpu(cpu: *const GowCpu) -> bool {
    SAMPLER_CPU.load(Ordering::Relaxed) == cpu as usize
}

/// Resident set size in KiB (Linux/Android procfs; 0 when unavailable).
fn rss_kb() -> u64 {
    if let Ok(s) = std::fs::read_to_string("/proc/self/status") {
        for line in s.lines() {
            if let Some(rest) = line.strip_prefix("VmRSS:") {
                let t = rest.trim().trim_end_matches("kB").trim();
                if let Ok(v) = t.parse::<u64>() { return v; }
            }
        }
    }
    0
}

/// Background sampler: every 2 s, log the guest RVA the game is at plus the
/// process RSS, so both a hang (e.g. stuck before D3D11CreateDevice) and a
/// memory leak are visible without a debugger. (The guest-heap figures are
/// logged by the allocator itself in big growth steps — see `win32.rs`.)
fn start_sampler(cpu: *mut GowCpu) {
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| {
        SAMPLER_CPU.store(cpu as usize, Ordering::Relaxed);
        let addr = cpu as usize;
        std::thread::spawn(move || loop {
            std::thread::sleep(std::time::Duration::from_secs(2));
            let cpu = addr as *mut GowCpu;
            let c = unsafe { &*cpu };
            if c.rip != 0 {
                crate::glog!(
                    "[gow.sample] rva=0x{:x} rsp=0x{:x} rbp=0x{:x} rcx=0x{:x} rdx=0x{:x} rsi=0x{:x} rdi=0x{:x} r8=0x{:x} rax=0x{:x} rbx=0x{:x} calls_missed={} unimpl={} rss={}MiB",
                    c.rip.wrapping_sub(c.image_base), c.gpr.rsp, c.gpr.rbp, c.gpr.rcx, c.gpr.rdx, c.gpr.rsi, c.gpr.rdi, c.gpr.r8, c.gpr.rax, c.gpr.rbx,
                    c.missing_indirect_calls, c.unimpl_hits,
                    rss_kb() / 1024
                );
                // Show the recent guest call ring for the MAIN cpu so a hang can
                // be traced to the exact call path, not just a single RVA.
                let t = format_trace(c);
                if !t.is_empty() {
                    crate::glog!("[gow.sample.trace] {t}");
                }
                // GOW_JOBTRACE: TaskManager + DxRenderThread counters
                // (RVAs from the lifted GoW.exe; diagnostic only). Separates
                // jobs queued vs in-flight vs lost, and submitted vs
                // presented frames, without a debugger.
                if std::env::var_os("GOW_JOBTRACE").is_some() {
                    let rd = |rva: u64| {
                        let a = c.image_base + rva;
                        if plausible_read(a, 8) { unsafe { *(a as *const i64) } } else { i64::MIN }
                    };
                    let rd32 = |rva: u64| {
                        let a = c.image_base + rva;
                        if plausible_read(a, 4) { unsafe { *(a as *const i32) } } else { i32::MIN }
                    };
                    // Job-group dump: when main spins in the wait-help
                    // (f_b35180/f_b33f50), rbx holds the group object;
                    // +0x10 staged, +0x20 outstanding, +0x28/+0x2c
                    // enqueued/completed, +0x5c max priority, +0x68
                    // dispatching. Separates in-flight vs staged vs
                    // orphaned-counter hangs.
                    let grp = LAST_GROUP.load(std::sync::atomic::Ordering::Relaxed);
                    crate::glog!("[gow.lastjob] seq={} job=0x{:x} func_rva=0x{:x} counter=0x{:x} group_ra=0x{:x}",
                        LAST_JOB_SEQ.load(std::sync::atomic::Ordering::Relaxed),
                        LAST_JOB.load(std::sync::atomic::Ordering::Relaxed),
                        LAST_JOB_FUNC.load(std::sync::atomic::Ordering::Relaxed).wrapping_sub(c.image_base),
                        LAST_JOB_COUNTER.load(std::sync::atomic::Ordering::Relaxed),
                        LAST_GROUP_RA.load(std::sync::atomic::Ordering::Relaxed));
                    let gd = |off: u64| {
                        let a = grp + off;
                        if plausible_read(a, 8) { unsafe { *(a as *const i64) } } else { i64::MIN }
                    };
                    let gd32 = |off: u64| {
                        let a = grp + off;
                        if plausible_read(a, 4) { unsafe { *(a as *const i32) } } else { i32::MIN }
                    };
                    crate::glog!("[gow.group] grp=0x{grp:x} staged10={} out20={} enq28={} done2c={} prio5c={} disp68={}",
                        gd(0x10), gd(0x20), gd32(0x28), gd32(0x2c), gd32(0x5c), gd32(0x68));
                    crate::glog!("[gow.jobs] workers={} wake={} total={} lvl0={} lvl1={} render_sub={} render_pres={} done_sub={} done_cons={} fence10={} fence20={} fence68={} fence28={} fence2c={}",
                        rd(0x238d700), rd32(0x238d750), rd(0x238d760), rd(0x238d768), rd(0x238d770),
                        rd32(0x2d50670), rd32(0x2d50680), rd32(0x2d5066c), rd32(0x2d50668),
                        rd(0x2d50650), rd(0x2d50660), rd32(0x2d506a8), rd32(0x2d50668), rd32(0x2d5066c));
                }
                // GOW_CPUSAMPLE: rip of every guest CPU, so a stuck worker/
                // fiber/render thread is visible, not just main.
                if std::env::var_os("GOW_CPUSAMPLE").is_some() {
                    let g = cpu_registry().lock().unwrap();
                    let mut parts = String::new();
                    for &a in g.iter() {
                        let cc = unsafe { &*(a as *const GowCpu) };
                        parts.push_str(&format!(" {:x}", cc.rip.wrapping_sub(cc.image_base)));
                    }
                    crate::glog!("[gow.cpus] n={} rips:{parts}", g.len());
                    // Trace rings of CPUs parked in fiber switch / job
                    // wait: names the job func each executor suspended in.
                    for &a in g.iter() {
                        let cc = unsafe { &*(a as *const GowCpu) };
                        let rip = cc.rip.wrapping_sub(cc.image_base);
                        if rip == 0xcfc2fc || rip == 0xcfc3c5 {
                            crate::glog!("[gow.cputrace] rip=0x{rip:x} rcx=0x{:x} rdx=0x{:x} rdi=0x{:x} trace={}",
                                cc.gpr.rcx, cc.gpr.rdx, cc.gpr.rdi, format_trace(cc));
                        }
                    }
                }
            }
        });
    });
}

/// Central dispatch loop. Runs until next_rva == STOP_RVA.
#[no_mangle]
pub unsafe extern "C" fn gow_run(cpu: *mut GowCpu, entry_rva: u32) {
    // NOTE: don't install a SIGSEGV handler by default — on Android ART wraps
    // sigaction and re-raising SIG_DFL kills the process mid-run. The HOST
    // harness (Termux, no ART) can opt in with `GOW_CRASHLOG=1` to pinpoint a
    // faulting guest RVA. (The Termux target is `target_os="android"`, so the
    // switch must be the env var, not a cfg.)
    static CRASHLOG_ONCE: std::sync::Once = std::sync::Once::new();
    CRASHLOG_ONCE.call_once(|| {
        if std::env::var_os("GOW_CRASHLOG").is_some() {
            crate::crashlog::install();
            crate::glog!("[gow.crashlog] SIGSEGV/SIGBUS/SIGABRT handler installed");
        }
    });
    crate::crashlog::set_current_cpu(cpu);
    start_sampler(cpu);
    let outermost = (*cpu).call_depth == 0;
    (*cpu).call_depth += 1;
    if outermost { cpu_register(cpu); }
    let c = &mut *cpu;
    // The registry is process-global and immutable, but a nested `gow_run`
    // (e.g. `crt::call` driving an `_initterm` callback / qsort comparator)
    // re-enters this function with `func_map` already populated. Rebuilding the
    // 96k-entry HashMap on every nested call was pure overhead and dominated the
    // profile. Only fill it when empty.
    if c.func_map.is_empty() {
        let map: HashMap<u32, GowFunc> = registry().iter().cloned().collect();
        c.func_map = map;
    }
    // Push a sentinel so the outermost `ret` ends the dispatch loop.
    gow_push64(cpu, STOP_RVA as u64);
    c.next_rva = entry_rva;
    let mut steps: u64 = 0;
    while c.next_rva != STOP_RVA {
        let rva = c.next_rva;
        c.rip = c.image_base + rva as u64;
        c.next_rva = STOP_RVA;
        match c.func_map.get(&rva).copied() {
            Some(f) => f(cpu),
            None => {
                // in-image target without a lifted function: try reading the first
                // bytes; if it is not a known entry we stop loudly.
                c.unimpl_hits += 1;
                // Log each distinct missing entry once (dedup): this is the
                // SILENT coverage hole (a computed/indirect target that landed
                // mid-function or in a gap). The old code only bumped the count,
                // so the log showed unimpl=N with no clue which RVA.
                if missing_entry_seen(rva) {
                    crate::glog!("[gow.MISSFN] dispatch to rva=0x{rva:x} — no lifted entry (from rip=0x{:x})",
                        c.rip.wrapping_sub(c.image_base));
                }
            }
        }
        steps += 1;
        if steps > 5_000_000_000 {
            crate::glog!("[gow] step budget exhausted");
            break;
        }
    }
    (*cpu).call_depth -= 1;
    if outermost && !is_sampler_cpu(cpu) { cpu_unregister(cpu); }
}

#[cfg(test)]
mod memfault_tests {
    #[test]
    fn memfault_log_caps_per_rva() {
        // Free-list builder walks thousands of distinct wild addresses from
        // one RVA; logging each (trace+regs+ranges) stalled boot for minutes.
        let rva = 0xdead_0001;
        let logged = (0..100u64).filter(|&a| super::memfault_seen(rva, a)).count();
        assert!(logged <= 8, "logged {logged} faults for one rva");
        // A different RVA still gets its first fault logged.
        assert!(super::memfault_seen(0xdead_0002, 0));
    }
}

#[cfg(test)]
mod jmp_stub_tests {
    use super::jmp_reg_stub;

    #[test]
    fn guard_dispatch_jmp_rax_decodes() {
        // The exact bytes at RVA 0xd3ac00 (__guard_dispatch_icall_fptr).
        assert_eq!(jmp_reg_stub(&[0xff, 0xe0, 0xcc]), Some(0));
        assert_eq!(jmp_reg_stub(&[0x48, 0xff, 0xe1]), Some(1));
        assert_eq!(jmp_reg_stub(&[0xff, 0xe7, 0xcc]), Some(7));
    }

    #[test]
    fn com_stack_args_start_past_return_and_shadow() {
        // Regression: com_args read stack from [rsp+0x20], one slot early
        // (shadow-space qword), shifting every DXVK trace stack arg.
        assert_eq!(super::com_stack_arg_offset(4), 0x28);
        assert_eq!(super::com_stack_arg_offset(5), 0x30);
        assert_eq!(super::com_stack_arg_offset(7), 0x40);
    }

    #[test]
    fn movmsk_ps_reads_all_four_lanes() {
        // Regression: 2-lane movmsk never returned 0xf, breaking the
        // cmpltps/movmskps/cmp 0xf radius bypass in f_156370 (entityZone02
        // Lua lookup rejected despite radius2 = -1 splat).
        assert_eq!(super::movmsk_ps([0xbf80_0000_bf80_0000, 0xbf80_0000_bf80_0000]), 0xf);
        assert_eq!(super::movmsk_ps([0x8000_0000_0000_0000, 0]), 0b0010);
        assert_eq!(super::movmsk_ps([0, 0x8000_0000_0000_0000]), 0b1000);
        assert_eq!(super::movmsk_ps([0, 0]), 0);
        assert_eq!(super::movmsk_pd([0x8000_0000_0000_0000, 0]), 0b01);
        assert_eq!(super::movmsk_pd([0, 0x8000_0000_0000_0000]), 0b10);
    }

    #[test]
    fn shufps_high_lanes_come_from_src() {
        // Regression: lanes 2,3 were selected from dst (43,710 call sites
        // with dst != src in the lifted game).
        let a = [0x1111_1111_0000_0000, 0x3333_3333_2222_2222];
        let b = [0xbbbb_bbbb_aaaa_aaaa, 0xdddd_dddd_cccc_cccc];
        // imm 0xe4 = identity shuffle: [a0,a1,b2,b3]
        assert_eq!(super::shufps_lanes(a, b, 0xe4),
            [0x1111_1111_0000_0000, 0xdddd_dddd_cccc_cccc]);
        // imm 0x00: [a0,a0,b0,b0]
        assert_eq!(super::shufps_lanes(a, b, 0x00),
            [0x0000_0000_0000_0000, 0xaaaa_aaaa_aaaa_aaaa]);
    }

    #[test]
    fn lua_gc_budget_scale_compensates_lifted_slowdown() {
        // Guest budget is wall-clock microseconds; lifted frames run
        // ~40x slower, so scale multiplies it (capped at 1s).
        assert_eq!(super::lua_gc_budget_scaled(250, 1), 250);
        assert_eq!(super::lua_gc_budget_scaled(250, 40), 10_000);
        assert_eq!(super::lua_gc_budget_scaled(250, 0), 250);
        assert_eq!(super::lua_gc_budget_scaled(u64::MAX, 40), 1_000_000);
    }

    #[test]
    fn non_stub_bytes_rejected() {
        assert_eq!(jmp_reg_stub(&[0xff, 0xd0, 0xcc]), None); // call rax
        assert_eq!(jmp_reg_stub(&[0x48, 0x8b, 0x00]), None);
        assert_eq!(jmp_reg_stub(&[0xff]), None);
    }
}
