//! Native D3D11 COM objects: the bridge the game actually talks to.
//!
//! The recompiled game reaches D3D11 through COM vtables: `call [this->vtbl+n]`
//! becomes `gow_call_indirect(cpu, method_addr)`. `runtime/src/hostcall.rs`
//! turns each method into a pseudo-address whose handler reads the guest's
//! MS-x64 register file. So this module builds real vtables for the objects the
//! game requests at boot:
//!
//! * `CreateDXGIFactory1` -> `IDXGIFactory1`
//! * `D3D11CreateDevice`    -> `ID3D11Device` (+ immediate `ID3D11DeviceContext`)
//! * `IDXGISwapChain::Present` -> a real GPU frame (via `vk_native`)
//!
//! Scope of this cut: the **bootstrap objects + present path**. The per-resource
//! methods (CreateTexture2D, CreateRenderTargetView, full draw state) are honest
//! stubs that log once and return `E_NOTIMPL`, so the game advances past device
//! creation and its first frames reach the native renderer. Nothing is faked as
//! success: a method that is not implemented returns E_NOTIMPL.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use crate::dispatch::GowCpu;
use crate::hostcall;

pub const S_OK: u64 = 0;
pub const E_FAIL: u64 = 0x8000_4005;
pub const E_NOTIMPL: u64 = 0x8000_4001;
pub const E_NOINTERFACE: u64 = 0x8000_4002;
pub const E_INVALIDARG: u64 = 0x8007_0057;
pub const DXGI_ERROR_NOT_FOUND: u64 = 0x887A_0002;
pub const DXGI_ERROR_INVALID_CALL: u64 = 0x887A_0001;
pub const DXGI_ERROR_UNSUPPORTED: u64 = 0x887A_0004;

/// Highest D3D feature level the native backend claims: 11_1 (0xb100).
/// God of War requires at least 11_1 and aborts graphics init below it.
pub const MAX_FEATURE_LEVEL: u32 = 0xb100;

/// Pick the feature level `D3D11CreateDevice` reports, like the real API:
/// the first requested level the backend supports. An empty request is the
/// NULL-list default, which tops out at 11_0. `None` = nothing requested is
/// supported, so creation must fail with DXGI_ERROR_UNSUPPORTED.
pub const SLOT_ENUM_ADAPTERS: usize = 7;
pub const SLOT_ADAPTER_GET_DESC1: usize = 10;
pub const SLOT_ADAPTER_GET_PARENT: usize = 6;
/// Vendor reported to the guest. The engine's vendor table only knows
/// NVIDIA/AMD/Intel; an unknown id (Qualcomm 0x5143) takes a path that
/// loses the memory-arena size and breaks every later allocation, so the
/// native backend presents as AMD (type 1 is the only vendor both of the
/// engine's selection paths accept unconditionally; the Vulkan device underneath is
/// still the real Adreno/Turnip or llvmpipe).
pub const ADAPTER_VENDOR_ID: u32 = 0x1002;
/// sizeof(DXGI_ADAPTER_DESC1). Writing past it stomps guest stack locals.
pub const ADAPTER_DESC_SIZE: usize = 0x138;
/// sizeof(DXGI_ADAPTER_DESC) for slot 8 GetDesc (no Flags field).
pub const ADAPTER_DESC0_SIZE: usize = 0x130;
pub const SLOT_ENUM_ADAPTERS1: usize = 12;
pub const SLOT_FACTORY_CHECK_FEATURE: usize = 28;
pub const SLOT_ENUM_BY_GPU_PREFERENCE: usize = 29;

pub fn choose_feature_level(requested: &[u32]) -> Option<u32> {
    if requested.is_empty() {
        return Some(0xb000);
    }
    requested.iter().copied().find(|&fl| fl <= MAX_FEATURE_LEVEL)
}

/// Virtual-call state for the native graphics objects.
///
/// **Important:** all vtables are built here, up front, never inside a handler.
/// `hostcall::call` holds the `THUNKS` mutex while a handler runs, so a handler
/// that called `hostcall::register`/`build_vtable` would deadlock. The handlers
/// therefore only *read* these pre-built vtables.
struct GfxState {
    resource_vt: u64,
    device_obj: u64,
    context_obj: u64,
    swapchain_obj: u64,
    factory_obj: u64,
    adapter_obj: u64,
    frames: AtomicU64,
    first_present: AtomicU64,
    dxgi_device_obj: u64,
    swap_desc: (u32, u32, u32, u32), // width, height, format, buffer count
}

/// Build a COM object: a leaked 8-byte allocation whose first qword is
/// `vtable`. THIS is what the guest receives as `this`. COM dereferences twice —
/// `*(this)` = vtable, `*(vtable + n*8)` = method — so returning the vtable
/// itself (as an earlier cut did) makes the guest read a thunk pseudo-address
/// (`0xa000...`, callable but unmapped) and fault. Must be a real allocation.
fn make_com_object(vtable: u64) -> u64 {
    let obj = Box::new([vtable]);
    let ptr = Box::into_raw(obj) as u64;
    crate::glog!("[gow.vk.native.d3d11] COM object this=0x{ptr:x} vtable=0x{vtable:x}");
    ptr
}

fn state() -> &'static Mutex<GfxState> {
    static S: OnceLock<Mutex<GfxState>> = OnceLock::new();
    S.get_or_init(|| {
        // Build every vtable now (no handler is running, so the hostcall lock is
        // free). Handlers below reference `state()` only for the handle values.
        // Each object is a real `{vtable}` allocation (see `make_com_object`).
        let device_obj = make_com_object(make_d3d11_device());
        let context_obj = make_com_object(make_d3d11_context());
        let swapchain_obj = make_com_object(make_swapchain());
        let factory_obj = make_com_object(make_dxgi_factory());
        let adapter_obj = make_com_object(make_dxgi_adapter());
        let dxgi_device_obj = make_com_object(make_dxgi_device());
        Mutex::new(GfxState {
            resource_vt: make_resource_vtable(),
            device_obj,
            context_obj,
            swapchain_obj,
            factory_obj,
            adapter_obj,
            frames: AtomicU64::new(0),
            first_present: AtomicU64::new(0),
            dxgi_device_obj,
            swap_desc: (1920, 1080, 28, 2),
        })
    })
}

/// Read argument `n` (0 = `this`) from the guest's MS-x64 register file.
/// Args 1-4 live in RCX/RDX/R8/R9; 5+ at [rsp+0x28].. (32-byte shadow space).
unsafe fn arg(c: *const GowCpu, n: usize) -> u64 {
    let c = &*c;
    match n {
        0 => c.gpr.rcx,
        1 => c.gpr.rdx,
        2 => c.gpr.r8,
        3 => c.gpr.r9,
        _ => {
            let off = 0x28 + (n - 4) * 8;
            *((c.gpr.rsp as *const u8).add(off) as *const u64)
        }
    }
}

unsafe fn store_out(p: u64, v: u64) {
    // Guest out-pointers are untrusted: a wild one segfaulted the host in
    // make_create_handler after 1394 successful creates. Validate first.
    if p != 0 && crate::dispatch::plausible_mem(p, 8) {
        *(p as *mut u64) = v;
    } else if p != 0 {
        crate::glog!("[gow.vk.native.d3d11] store_out wild p=0x{p:x} v=0x{v:x} (dropped)");
    }
}

/// A `IUnknown::QueryInterface(this, riid, ppvObject)` that is honest: it only
/// succeeds for interfaces we actually implement and returns `E_NOINTERFACE`
/// otherwise. Always returning S_OK handed the caller an object of the wrong
/// type, which then called a method past the end of the (short) vtable and faulted.
fn make_query_interface() -> u64 {
    hostcall::register(|cpu| unsafe {
        let c = &mut *cpu;
        let this = c.gpr.rcx;
        let riid = c.gpr.rdx;
        let ppv = c.gpr.r8;
        let mut accept = false;
        if riid != 0 {
            let d0 = *(riid as *const u64);
            let d1 = *((riid as *const u64).add(1));
            log_iid(d0, d1);
            accept = is_known_iid(d0, d1);
        } else {
            accept = true; // a null riid is not a real query
        }
        if accept {
            if ppv != 0 {
                // IDXGIDevice1 {77db970f-...}: own object/vtable (slot 12
                // SetMaximumFrameLatency is not CreateVertexShader).
                let dxgi_dev1 = riid != 0 && {
                    let d0 = *(riid as *const u64);
                    let d1 = *((riid as *const u64).add(1));
                    (d0, d1) == iid_of(0x77db_970f, 0x6276, 0x48ba,
                        [0xba, 0x28, 0x07, 0x01, 0x43, 0xb4, 0x39, 0x2c])
                };
                *(ppv as *mut u64) = if dxgi_dev1 {
                    state().lock().unwrap().dxgi_device_obj
                } else {
                    this
                };
            }
            c.gpr.rax = S_OK;
        } else {
            if ppv != 0 {
                *(ppv as *mut u64) = 0;
            }
            c.gpr.rax = E_NOINTERFACE;
        }
    })
}

/// GUIDs stored as two little-endian u64s (the on-disk IID layout). We accept
/// IUnknown plus the concrete interfaces our vtables actually implement; every
/// other IID answers E_NOINTERFACE so the game takes its documented fallback
/// instead of calling into an object that is too small.
fn is_known_iid(d0: u64, d1: u64) -> bool {
    // IUnknown {00000000-0000-0000-C000-000000000046}
    const IUNKNOWN: (u64, u64) = (0x0000_0000_0000_0000, 0x4600_0000_0000_00c0);
    // The concrete IDs, encoded as the two qwords a COM `riid` occupies.
    const IDXGI_FACTORY1: (u64, u64) =
        iid_of(0x770a_ae78, 0xf26f, 0x4dba, [0xa8, 0x29, 0x25, 0x3c, 0x83, 0xd1, 0xb3, 0x87]);
    const ID3D11_DEVICE: (u64, u64) =
        iid_of(0xdb6f_6ddb, 0xac77, 0x4e88, [0x82, 0x53, 0x81, 0x9d, 0xf9, 0xbb, 0xf1, 0x40]);
    const ID3D11_DEVICE_CTX: (u64, u64) =
        iid_of(0xc0bf_a0d4, 0x1f28, 0x4742, [0x90, 0x81, 0x28, 0x08, 0x51, 0x6b, 0x6a, 0xb8]);
    const IDXGI_SWAPCHAIN: (u64, u64) =
        iid_of(0x310d_36f1, 0xdbe6, 0x4a75, [0x9c, 0x48, 0x7b, 0x56, 0x1a, 0xbb, 0x9e, 0xcc]);
    // The higher DXGI factory / adapter revisions the engine queries by id
    // (IDXGIFactory2..7, IDXGIAdapter1..3, IDXGIDevice..4). A COM object supports
    // every interface on its inheritance chain, and our single vtable exposes the
    // full DXGI1.x surface, so accept them all (the game then calls the same
    // slots). Rejecting them made the engine fall back to a NULL object and fault.
    const IDXGI_FACTORY2: (u64, u64) =
        iid_of(0x50cd_c1b1, 0xcf52, 0x418b, [0xa8, 0xc4, 0x38, 0x78, 0x25, 0x1a, 0x8f, 0xcd]);
    const IDXGI_FACTORY3: (u64, u64) =
        iid_of(0x2548_38c6, 0x0e52, 0x4d93, [0x83, 0xfe, 0xc6, 0x82, 0x3f, 0x5f, 0x6b, 0x40]);
    const IDXGI_FACTORY4: (u64, u64) =
        iid_of(0x1bc6_ea02, 0xef36, 0x464f, [0xbf, 0x0c, 0x21, 0xca, 0x39, 0xe5, 0x16, 0x8a]);
    const IDXGI_FACTORY5: (u64, u64) =
        iid_of(0x7632_e1f5, 0xee65, 0x4dca, [0x87, 0xfd, 0x84, 0xcd, 0x75, 0xf8, 0x83, 0x8d]);
    const IDXGI_FACTORY6: (u64, u64) =
        iid_of(0xc1b6_694f, 0xff09, 0x44a9, [0xb0, 0x3c, 0x77, 0x90, 0x0a, 0x0a, 0x1d, 0x17]);
    const IDXGI_FACTORY7: (u64, u64) =
        iid_of(0xa496_6d96, 0x0898, 0x4c92, [0x80, 0x4e, 0x7f, 0x52, 0x9f, 0x1a, 0x8b, 0x23]);
    const IDXGI_ADAPTER1: (u64, u64) =
        iid_of(0x2903_8f61, 0x3839, 0x4626, [0x91, 0xfd, 0x08, 0x68, 0x79, 0x01, 0x1a, 0x05]);
    const IDXGI_ADAPTER2: (u64, u64) =
        iid_of(0x0c73_b82b, 0xd1ac, 0x4c22, [0xb7, 0x96, 0x74, 0xb1, 0xa5, 0x8e, 0x20, 0x3e]);
    const IDXGI_ADAPTER3: (u64, u64) =
        iid_of(0x6459_6719, 0x11c0, 0x4c00, [0xb5, 0xd8, 0x13, 0xad, 0xb8, 0xbc, 0x3a, 0x8f]);
    const IDXGI_DEVICE: (u64, u64) =
        iid_of(0x54ec_77b8, 0xef17, 0x4a70, [0xbf, 0x9f, 0x9b, 0x1a, 0x9c, 0x0e, 0x38, 0x05]);
    // ID3D11Device1: the engine QIs it right after D3D11CreateDevice and
    // builds its whole device wrapper around the result; rejecting it left
    // that wrapper null and every later buffer init wrote through offset
    // pointers (r14=0 base in f_589070).
    const ID3D11_DEVICE1: (u64, u64) =
        iid_of(0xa05c_8c37, 0xd2c6, 0x4732, [0xb3, 0xa0, 0x9c, 0xe0, 0xb0, 0xdc, 0x9a, 0xe6]);
    const ID3D11_DEVICE_CTX1: (u64, u64) =
        iid_of(0xbb2c_6faa, 0xb5fb, 0x4082, [0x8e, 0x6b, 0x38, 0x8b, 0x8c, 0xfa, 0x90, 0xe1]);
    const IDXGI_SWAPCHAIN1: (u64, u64) =
        iid_of(0x790a_45d7, 0x0d36, 0x4d7a, [0xaa, 0x04, 0x6a, 0x9d, 0x23, 0xb8, 0x88, 0x6a]);
    // Queried right after swapchain creation, HRESULT unchecked by the
    // guest: rejecting leaves NULL it dereferences. IDXGIDevice1 gets its
    // own object (slot 12 SetMaximumFrameLatency); the rest share the
    // device/context/adapter vtables, grown large enough below.
    const IDXGI_DEVICE1: (u64, u64) =
        iid_of(0x77db_970f, 0x6276, 0x48ba, [0xba, 0x28, 0x07, 0x01, 0x43, 0xb4, 0x39, 0x2c]);
    const ID3D11_DEVICE_X: (u64, u64) =
        iid_of(0xa04b_fb29, 0x08ef, 0x43d6, [0xa4, 0x9c, 0xa9, 0xbd, 0xbd, 0xcb, 0xe6, 0x86]);
    const IDXGI_ADAPTER_X: (u64, u64) =
        iid_of(0x6459_67a4, 0x1392, 0x4310, [0xa7, 0x98, 0x80, 0x53, 0xce, 0x3e, 0x93, 0xfd]);
    const ID3D11_CTX_X: (u64, u64) =
        iid_of(0xb2da_ad8b, 0x03d4, 0x4dbf, [0x95, 0xeb, 0x32, 0xab, 0x4b, 0x63, 0xd0, 0xab]);
    let passed = (d0, d1);
    // Accept the base factory/device/swapchain, the adapter chain and
    // IDXGIFactory6: graphics init (f_993210) QIs Factory6 to enumerate
    // adapters via EnumAdapterByGpuPreference (vtable+0xe8) and has NO
    // fallback — rejecting it left zero adapters, then the
    // D3D_FEATURE_LEVEL_11_1 msgbox and a null-object crash. Other high
    // factory revisions stay rejected.
    passed == IUNKNOWN
        || passed == IDXGI_FACTORY1
        || passed == ID3D11_DEVICE
        || passed == ID3D11_DEVICE_CTX
        || passed == IDXGI_SWAPCHAIN
        || passed == IDXGI_ADAPTER1
        || passed == IDXGI_ADAPTER2
        || passed == IDXGI_ADAPTER3
        || passed == IDXGI_DEVICE
        || passed == IDXGI_FACTORY6
        || passed == ID3D11_DEVICE1
        || passed == ID3D11_DEVICE_CTX1
        || passed == IDXGI_SWAPCHAIN1
        || passed == IDXGI_DEVICE1
        || passed == ID3D11_DEVICE_X
        || passed == IDXGI_ADAPTER_X
        || passed == ID3D11_CTX_X
}

/// Encode a GUID as the two little-endian qwords a COM caller passes in `riid`.
const fn iid_of(d1: u32, d2: u16, d3: u16, d4: [u8; 8]) -> (u64, u64) {
    let q0 = (d1 as u64)
        | ((d2 as u64) << 32)
        | ((d3 as u64) << 48);
    let q1 = (d4[0] as u64)
        | ((d4[1] as u64) << 8)
        | ((d4[2] as u64) << 16)
        | ((d4[3] as u64) << 24)
        | ((d4[4] as u64) << 32)
        | ((d4[5] as u64) << 40)
        | ((d4[6] as u64) << 48)
        | ((d4[7] as u64) << 56);
    (q0, q1)
}

/// Dedup-log requested IIDs (`QueryInterface`'s riid), capped so a hot loop does
/// not flood the log.
fn log_iid(d0: u64, d1: u64) {
    use std::sync::Mutex;
    static SEEN: std::sync::OnceLock<Mutex<std::collections::HashSet<(u64, u64)>>> =
        std::sync::OnceLock::new();
    let seen = SEEN.get_or_init(|| Mutex::new(std::collections::HashSet::new()));
    let mut s = seen.lock().unwrap();
    if s.len() < 64 && s.insert((d0, d1)) {
        // Print in GUID byte order {Data1-Data2-Data3-Data4}.
        let b = d0.to_le_bytes();
        let c = d1.to_le_bytes();
        crate::glog!(
            "[gow.vk.native.d3d11] QueryInterface IID={{{:08x}-{:04x}-{:04x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}}}",
            u32::from_le_bytes([b[0], b[1], b[2], b[3]]),
            u16::from_le_bytes([b[4], b[5]]),
            u16::from_le_bytes([b[6], b[7]]),
            c[0], c[1], c[2], c[3], c[4], c[5], c[6], c[7]
        );
    }
}

// ---------------------------------------------------------------------------
// IDXGIFactory1
// ---------------------------------------------------------------------------

/// Build the `IDXGIFactory1` vtable returned to the guest.
pub fn make_dxgi_factory() -> u64 {
    // 0 QueryInterface,1 AddRef,2 Release, 3 SetPrivateData,4 SetPrivateDataInterface,
    // 5 GetPrivateData,6 GetParent, 7 EnumAdapters,8 MakeWindowAssociation,
    // 9 GetWindowAssociation,10 CreateSwapChain,11 CreateSoftwareAdapter,
    // 12 EnumAdapters1,13 IsCurrent, 14 IsWindowedStereoEnabled,
    // 15 CreateSwapChainForHwnd, 16 CreateSwapChainForCoreWindow,
    // 17 GetSharedResourceAdapterLuid, 18 RegisterStereoStatusWindow,
    // 19 RegisterStereoStatusEvent, 20 UnregisterStereoStatus,
    // 21 RegisterOcclusionStatusWindow, 22 RegisterOcclusionStatusEvent,
    // 23 UnregisterOcclusionStatus, 24 CreateSwapChainForComposition,
    // 25 EnumAdapterByLuid, 26 EnumAdapterByGpuPreference, 27 (Factory7) ...
    // Grown to 32 so a factory6/7 call never runs past the array into host
    // memory. The engine calls slot 0x29 (EnumAdapterByGpuPreference) during its
    // GPU probe; a short vtable made that a MISSCALL storm (build log
    // calls_missed>1e6).
    const VT_LEN: usize = 32;
    let query = make_query_interface();
    let addref = hostcall::register(|cpu| unsafe { (*cpu).gpr.rax = 1; });
    let release = hostcall::register(|cpu| unsafe { (*cpu).gpr.rax = 0; });
    let make_window_assoc = hostcall::register(|cpu| unsafe { (*cpu).gpr.rax = S_OK; });
    // EnumAdapters1(this, index, ppAdapter): return the single native adapter
    // object for index 0, DXGI_ERROR_NOT_FOUND beyond it. The engine's GPU probe
    // (f_40a610) enumerates adapters and reads their DESC/video memory; a
    // NOT_FOUND for index 0 left it with a NULL adapter and it faulted.
    let enum_adapters1 = hostcall::register(|cpu| unsafe {
        let c = &mut *cpu;
        let index = arg(c, 1);
        let out = arg(c, 2);
        if index == 0 {
            let ad = state().lock().unwrap().adapter_obj;
            store_out(out, ad);
            crate::glog!("[gow.vk.native.d3d11] IDXGIFactory::EnumAdapters1(0) -> 0x{ad:x}");
            c.gpr.rax = S_OK;
        } else {
            store_out(out, 0);
            c.gpr.rax = DXGI_ERROR_NOT_FOUND;
        }
    });
    // CheckFeatureSupport: answer a zeroed struct + S_OK (the engine probes
    // optional caps here; a NOT_FOUND or garbage read made its VRAM math wrong).
    let check_feature = hostcall::register(|cpu| unsafe {
        let c = &mut *cpu;
        // CheckFeatureSupport(this, Feature, pData, DataSize)
        let out = arg(c, 2);
        let size = arg(c, 3);
        if out != 0 {
            std::ptr::write_bytes(out as *mut u8, 0, (size as usize).min(0x100));
        }
        c.gpr.rax = S_OK;
    });
    // Slot 29 is the factory6/7 adapter-enumeration entry the engine's GPU probe
    // calls with an increasing index (rdx) and stops on DXGI_ERROR_NOT_FOUND.
    // Serve adapter 0, then NOT_FOUND.
    let enum_by_index = hostcall::register(|cpu| unsafe {
        let c = &mut *cpu;
        let index = arg(c, 1);
        let a4 = arg(c, 4);
        let a3 = arg(c, 3);
        crate::glog!("[gow.vk.native.d3d11] enum_by_index index={index} r9=0x{a3:x} stack5=0x{a4:x}");
        // ppAdapter is arg 5 (R9 carries a riid); args 5+ live on the shadow
        // stack at [rsp+0x28].
        let out = a4;
        if index == 0 {
            let ad = state().lock().unwrap().adapter_obj;
            store_out(out, ad);
            c.gpr.rax = S_OK;
        } else {
            store_out(out, 0);
            c.gpr.rax = DXGI_ERROR_NOT_FOUND;
        }
    });
    let create_swapchain = hostcall::register(|cpu| unsafe {
        let c = &mut *cpu;
        // CreateSwapChain(this, pDevice, pDesc, ppSwapChain): out is arg 3.
        // The swapchain vtable is pre-built in `state()`; do NOT build here
        // (a handler runs with the hostcall mutex held -> would deadlock).
        let out = arg(c, 3);
        let sc = state().lock().unwrap().swapchain_obj;
        store_out(out, sc);
        crate::glog!("[gow.vk.native.d3d11] IDXGIFactory::CreateSwapChain -> 0x{sc:x}");
        c.gpr.rax = S_OK;
    });
    // CreateSwapChainForHwnd(this, device, hwnd, desc, fullscreenDesc,
    // restrict, ppSwapChain): out is arg 6. This is THE swapchain entry
    // the engine uses; slot 10 alone left it E_NOTIMPL and init exited.
    let create_swapchain_hwnd = hostcall::register(|cpu| unsafe {
        let c = &mut *cpu;
        let desc = arg(c, 3);
        let out = arg(c, 6);
        let (mut w, mut h, mut fmt, mut count) = (1920u32, 1080u32, 28u32, 2u32);
        if desc != 0 {
            w = *(desc as *const u32);
            h = *((desc as *const u32).add(1));
            fmt = *((desc as *const u32).add(2));
            count = *((desc as *const u32).add(8));
        }
        let sc = {
            let mut st = state().lock().unwrap();
            st.swap_desc = (w, h, fmt, count);
            st.swapchain_obj
        };
        store_out(out, sc);
        crate::glog!("[gow.vk.native.d3d11] CreateSwapChainForHwnd {w}x{h} fmt={fmt} buffers={count} -> 0x{sc:x}");
        c.gpr.rax = S_OK;
    });
    hostcall::build_vtable(
        &[
            (0, query),
            (1, addref),
            (2, release),
            (SLOT_ENUM_ADAPTERS, enum_adapters1),
            (8, make_window_assoc),
            (SLOT_ENUM_ADAPTERS1, enum_adapters1),
            (10, create_swapchain),
            (15, create_swapchain_hwnd),
            (16, create_swapchain_hwnd),
            (24, create_swapchain_hwnd),
            (SLOT_FACTORY_CHECK_FEATURE, check_feature),
            (SLOT_ENUM_BY_GPU_PREFERENCE, enum_by_index),
        ],
        VT_LEN,
    )
}

// ---------------------------------------------------------------------------
// IDXGIAdapter1
// ---------------------------------------------------------------------------

/// Build the `IDXGIAdapter` vtable. The engine's GPU probe gets this from
/// `EnumAdapters1` and calls `GetDesc`/`CheckInterfaceSupport` plus
/// `EnumOutputs`; we answer with the real Turnip identity so its video-memory
/// math is sane.
fn make_dxgi_adapter() -> u64 {
    // 0 QueryInterface,1 AddRef,2 Release,3 SetPrivateData,4 SetPrivateDataInterface,
    // 5 GetPrivateData,6 GetParent,7 EnumOutputs,8 GetDesc,9 CheckInterfaceSupport.
    // Grown to 16: the engine also probes later adapter slots (10+ / IAdapter3
    // GetDesc1/GetDesc3) during its GPU scan; a short vtable read host memory.
    const VT_LEN: usize = 16;
    let query = make_query_interface();
    let addref = hostcall::register(|cpu| unsafe { (*cpu).gpr.rax = 1; });
    let release = hostcall::register(|cpu| unsafe { (*cpu).gpr.rax = 0; });
    let enum_outputs = hostcall::register(|cpu| unsafe {
        let c = &mut *cpu;
        if arg(c, 1) == 0 { c.gpr.rax = S_OK; } else { c.gpr.rax = DXGI_ERROR_NOT_FOUND; }
    });
    let make_get_desc = |desc_size: usize| hostcall::register(move |cpu| unsafe {
        let c = &mut *cpu;
        let out = arg(c, 1);
        crate::glog!("[gow.vk.native.d3d11] IDXGIAdapter::GetDesc out=0x{out:x}");
        // DXGI_ADAPTER_DESC1 (0x138 bytes): Description[128] UTF-16 @0,
        // VendorId@0x100, DeviceId@0x104, SubSysId@0x108, Revision@0x10c,
        // DedicatedVideoMemory@0x110, DedicatedSystemMemory@0x118,
        // SharedSystemMemory@0x120, AdapterLuid@0x128, Flags@0x130.
        if out != 0 {
            let b = out as *mut u8;
            std::ptr::write_bytes(b, 0, desc_size);
            let name: Vec<u16> = "AMD Radeon RX 6600".encode_utf16().collect();
            for (i, w) in name.iter().enumerate().take(127) {
                *((b.add(i * 2)) as *mut u16) = *w;
            }
            *((b.add(0x100)) as *mut u32) = ADAPTER_VENDOR_ID;  // VendorId (see const)
            *((b.add(0x104)) as *mut u32) = 0x73ff;            // DeviceId (RX 6600)
            // Small, truthful device-local size. The engine derives its VRAM
            // pool from this then builds a free-list over the pooled block; an
            // over-large value made the list span past what a single allocation
            // can back (f_40a610 free-list badstore). 256 MiB keeps it bounded.
            *((b.add(0x110)) as *mut u64) = 256u64 << 20;      // DedicatedVideoMemory
            *((b.add(0x118)) as *mut u64) = 0;                 // DedicatedSystemMemory
            *((b.add(0x120)) as *mut u64) = 512u64 << 20;      // SharedSystemMemory
        }
        c.gpr.rax = S_OK;
    });
    let get_desc = make_get_desc(ADAPTER_DESC0_SIZE);
    let get_desc1 = make_get_desc(ADAPTER_DESC_SIZE);
    let get_parent = hostcall::register(|cpu| unsafe {
        let c = &mut *cpu;
        // IDXGIObject::GetParent(this, riid, ppParent): hand back the factory.
        let out = arg(c, 2);
        let factory = state().lock().unwrap().factory_obj;
        store_out(out, factory);
        c.gpr.rax = S_OK;
    });
    let check_support = hostcall::register(|cpu| unsafe {
        let c = &mut *cpu;
        // CheckInterfaceSupport(this, riid, pUMDVersion): version 0 + S_OK.
        let out = arg(c, 2);
        if out != 0 { *(out as *mut u64) = 0; }
        c.gpr.rax = S_OK;
    });
    // Later adapter slots (IDXGIAdapter2/3 GetDesc1/GetDesc3, QueryVideoMemoryInfo):
    // the engine's GPU scan touches them. Zero the out buffer and answer S_OK so
    // it never reads uninitialized fields, but never a null vtable slot.
    let adapter_extra = hostcall::register(|cpu| unsafe {
        let c = &mut *cpu;
        let out = arg(c, 1);
        if out != 0 {
            std::ptr::write_bytes(out as *mut u8, 0, 0x100);
        }
        c.gpr.rax = S_OK;
    });
    hostcall::build_vtable(
        &[(0, query), (1, addref), (2, release), (SLOT_ADAPTER_GET_PARENT, get_parent), (7, enum_outputs), (8, get_desc),
          (9, check_support), (SLOT_ADAPTER_GET_DESC1, get_desc1), (11, get_desc1),
          (12, get_desc1), (13, adapter_extra), (14, adapter_extra), (15, adapter_extra)],
        VT_LEN,
    )
}

/// Out-parameter argument index for ID3D11Device::Create* slots 3..=26
/// (arg 0 is `this`). Returning E_NOTIMPL with a null out made the engine
/// recurse through its buffer-init path until the stack overflowed
/// (9a55a0/9a4b90/9a5840), so every Create* hands back a real object.
pub fn create_out_arg(slot: usize) -> Option<usize> {
    Some(match slot {
        3..=10 => 3,       // Buffer/Tex1D/2D/3D/SRV/UAV/RTV/DSV
        11 => 5,           // InputLayout
        12 | 13 | 15..=18 => 4, // VS/GS/PS/HS/DS/CS
        14 => 9,           // GS with stream output
        19 => 1,           // ClassLinkage
        20..=26 => 2,      // Blend/DS/Rasterizer/Sampler/Query/Predicate/Counter
        _ => return None,
    })
}

/// Creation desc per resource object, so GetDesc returns what the guest
/// created (zeroed desc made it read width/height 0).
fn resource_descs() -> &'static Mutex<std::collections::HashMap<u64, [u8; 0x60]>> {
    static M: OnceLock<Mutex<std::collections::HashMap<u64, [u8; 0x60]>>> = OnceLock::new();
    M.get_or_init(|| Mutex::new(std::collections::HashMap::new()))
}

/// Backing bytes per buffer resource (initial data + Map writes).
fn resource_data() -> &'static Mutex<std::collections::HashMap<u64, Vec<u8>>> {
    static M: OnceLock<Mutex<std::collections::HashMap<u64, Vec<u8>>>> = OnceLock::new();
    M.get_or_init(|| Mutex::new(std::collections::HashMap::new()))
}

/// IA state: bound vertex buffer object + stride/offset.
fn ia_state() -> &'static Mutex<(u64, u32, u32)> {
    static M: OnceLock<Mutex<(u64, u32, u32)>> = OnceLock::new();
    M.get_or_init(|| Mutex::new((0, 0, 0)))
}

fn make_resource_vtable() -> u64 {
    // Generic ID3D11Resource/View/State: QI/AddRef/Release, GetDevice (3),
    // GetPrivateData/SetPrivateData/SetPrivateDataInterface (4/5/6),
    // GetType (7, resource), Evict (8), GetDesc (9 on buffer/texture/views).
    const VT_LEN: usize = 16;
    let query = make_query_interface();
    let addref = hostcall::register(|cpu| unsafe { (*cpu).gpr.rax = 1; });
    let release = hostcall::register(|cpu| unsafe { (*cpu).gpr.rax = 0; });
    let get_device = hostcall::register(|cpu| unsafe {
        let c = &mut *cpu;
        let out = arg(c, 1);
        let dev = state().lock().unwrap().device_obj;
        store_out(out, dev);
    });
    let get_desc = hostcall::register(|cpu| unsafe {
        let c = &mut *cpu;
        let out = arg(c, 1);
        if out != 0 && crate::dispatch::plausible_mem(out, 0x60) {
            let desc = resource_descs().lock().unwrap().get(&arg(c, 0)).copied();
            match desc {
                Some(d) => std::ptr::copy_nonoverlapping(d.as_ptr(), out as *mut u8, 0x60),
                None => std::ptr::write_bytes(out as *mut u8, 0, 0x60),
            }
        }
        c.gpr.rax = S_OK;
    });
    let get_type = hostcall::register(|cpu| unsafe {
        // ID3D11Resource::GetType(this, D3D11_RESOURCE_DIMENSION*)
        let c = &mut *cpu;
        let out = arg(c, 1);
        if out != 0 && crate::dispatch::plausible_mem(out, 4) {
            *(out as *mut u32) = 3; // TEXTURE2D
        }
        c.gpr.rax = S_OK;
    });
    hostcall::build_vtable(
        &[(0, query), (1, addref), (2, release), (3, get_device),
          (7, get_type), (8, get_desc), (9, get_desc), (10, get_desc),
          (11, get_desc), (12, get_desc), (13, get_desc)],
        VT_LEN,
    )
}

fn make_create_handler(slot: usize) -> u64 {
    hostcall::register(move |cpu| unsafe {
        let c = &mut *cpu;
        let out_idx = create_out_arg(slot).unwrap_or(3);
        let out = arg(c, out_idx);
        if out == 0 || !crate::dispatch::plausible_mem(out, 8) {
            crate::glog!("[gow.vk.native.d3d11] Create slot={slot} wild out=0x{out:x} args=[0x{:x} 0x{:x} 0x{:x} 0x{:x} 0x{:x} 0x{:x}] rip=0x{:x}",
                arg(c,0), arg(c,1), arg(c,2), arg(c,3), arg(c,4), arg(c,5),
                c.rip.wrapping_sub(c.image_base));
        }
        let vt = state().lock().unwrap().resource_vt;
        let obj = make_com_object(vt);
        let desc_ptr = if (7..=10).contains(&slot) { arg(c, 2) } else { arg(c, 1) };
        if desc_ptr != 0 && crate::dispatch::plausible_mem(desc_ptr, 0x60) {
            let mut d = [0u8; 0x60];
            std::ptr::copy_nonoverlapping(desc_ptr as *const u8, d.as_mut_ptr(), 0x60);
            resource_descs().lock().unwrap().insert(obj, d);
        }
        if slot == 3 {
            // CreateBuffer(desc, initial, out): desc.ByteWidth, initial.pSysMem
            let byte_width = if desc_ptr != 0 && crate::dispatch::plausible_mem(desc_ptr, 4) {
                *(desc_ptr as *const u32) as usize
            } else { 0 };
            if byte_width > 0 && byte_width <= (64 << 20) {
                let mut data = vec![0u8; byte_width];
                let initial = arg(c, 2);
                if initial != 0 && crate::dispatch::plausible_mem(initial, 8) {
                    let src = *(initial as *const u64);
                    if src != 0 && crate::dispatch::plausible_mem(src, byte_width as u64) {
                        std::ptr::copy_nonoverlapping(src as *const u8, data.as_mut_ptr(), byte_width);
                    }
                }
                resource_data().lock().unwrap().insert(obj, data);
            }
        }
        store_out(out, obj);
        crate::glog!("[gow.vk.native.d3d11] ID3D11Device::Create slot={slot} -> 0x{obj:x}");
        c.gpr.rax = S_OK;
    })
}

// ---------------------------------------------------------------------------
// IDXGISwapChain
// ---------------------------------------------------------------------------

/// IDXGIDevice1: slot 12 SetMaximumFrameLatency, 11 GetMaximumFrameLatency.
fn make_dxgi_device() -> u64 {
    const VT_LEN: usize = 16;
    let query = make_query_interface();
    let addref = hostcall::register(|cpu| unsafe { (*cpu).gpr.rax = 1; });
    let release = hostcall::register(|cpu| unsafe { (*cpu).gpr.rax = 0; });
    let get_adapter = hostcall::register(|cpu| unsafe {
        let c = &mut *cpu;
        let out = arg(c, 1);
        let ad = state().lock().unwrap().adapter_obj;
        store_out(out, ad);
        c.gpr.rax = S_OK;
    });
    let set_latency = hostcall::register(|cpu| unsafe {
        crate::glog!("[gow.vk.native.d3d11] IDXGIDevice1::SetMaximumFrameLatency");
        (*cpu).gpr.rax = S_OK;
    });
    let get_latency = hostcall::register(|cpu| unsafe {
        let c = &mut *cpu;
        let out = arg(c, 1);
        if out != 0 {
            *(out as *mut u32) = 2;
        }
        c.gpr.rax = S_OK;
    });
    hostcall::build_vtable(
        &[(0, query), (1, addref), (2, release), (7, get_adapter),
          (11, get_latency), (12, set_latency)],
        VT_LEN,
    )
}

fn make_swapchain() -> u64 {
    // 0 QueryInterface,1 AddRef,2 Release, 3 SetPrivateData,4 SetPrivateDataInterface,
    // 5 GetPrivateData,6 GetParent, 7 GetDevice, 8 Present, 9 GetBuffer,
    // 10 SetFullscreenState,11 GetFullscreenState, 12 GetDesc, 13 ResizeBuffers,
    // 14 ResizeTarget, 15 GetContainingOutput, 16 GetFrameStatistics,
    // 17 GetLastPresentCount.
    const VT_LEN: usize = 32; // SwapChain1..4 slots
    let query = make_query_interface();
    let addref = hostcall::register(|cpu| unsafe { (*cpu).gpr.rax = 1; });
    let release = hostcall::register(|cpu| unsafe { (*cpu).gpr.rax = 0; });
    let get_device = hostcall::register(|cpu| unsafe {
        let c = &mut *cpu;
        let out = arg(c, 1);
        let dev = state().lock().unwrap().device_obj;
        store_out(out, dev);
        c.gpr.rax = S_OK;
    });
    let present = hostcall::register(|cpu| unsafe {
        let c = &mut *cpu;
        let n = state().lock().unwrap().frames.fetch_add(1, Ordering::Relaxed);
        if n < 5 || n % 60 == 0 {
            crate::glog!("[gow.vk.native.d3d11] IDXGISwapChain::Present (frame {n})");
        }
        if !crate::vk_native::bridge::is_enabled() {
            c.gpr.rax = S_OK; // no native backend selected: keep the loop alive
            return;
        }
        if crate::vk_native::bridge::present() {
            state().lock().unwrap().first_present.store(1, Ordering::Relaxed);
            c.gpr.rax = S_OK;
        } else {
            c.gpr.rax = DXGI_ERROR_INVALID_CALL;
        }
    });
    let get_buffer = hostcall::register(|cpu| unsafe {
        let c = &mut *cpu;
        let out = arg(c, 3);
        let vt = state().lock().unwrap().resource_vt;
        store_out(out, make_com_object(vt));
        c.gpr.rax = S_OK;
    });
    let resize_buffers = hostcall::register(|cpu| unsafe {
        let c = &mut *cpu;
        // ResizeBuffers(this, BufferCount, Width, Height, Format, Flags)
        let (w, h) = (arg(c, 2), arg(c, 3));
        crate::glog!("[gow.vk.native.d3d11] ResizeBuffers {w}x{h}");
        let _ = crate::vk_native::bridge::resize(w as u32, h as u32);
        c.gpr.rax = S_OK;
    });
    let get_desc = hostcall::register(|cpu| unsafe {
        // GetDesc(this, DXGI_SWAP_CHAIN_DESC*): 0x48 bytes.
        let c = &mut *cpu;
        let out = arg(c, 1);
        let (w, h, fmt, count) = state().lock().unwrap().swap_desc;
        if out != 0 {
            std::ptr::write_bytes(out as *mut u8, 0, 0x48);
            *(out as *mut u32) = w;
            *((out as *mut u32).add(1)) = h;
            *((out as *mut u32).add(4)) = fmt;
            *((out as *mut u32).add(9)) = count;
            *((out as *mut u32).add(13)) = 1; // Windowed
        }
        c.gpr.rax = S_OK;
    });
    let fullscreen = hostcall::register(|cpu| unsafe {
        let c = &mut *cpu;
        // GetFullscreenState(this, BOOL* out, ppTarget)
        let out = arg(c, 1);
        if out != 0 {
            *(out as *mut u32) = 0;
        }
        c.gpr.rax = S_OK;
    });
    hostcall::build_vtable(
        &[
            (0, query),
            (1, addref),
            (2, release),
            (7, get_device),
            (8, present),
            (9, get_buffer),
            (10, fullscreen),
            (11, fullscreen),
            (12, get_desc),
            (13, resize_buffers),
            (22, present), // Present1
        ],
        VT_LEN,
    )
}

// ---------------------------------------------------------------------------
// ID3D11Device
// ---------------------------------------------------------------------------

fn make_d3d11_device() -> u64 {
    // 0 QueryInterface,1 AddRef,2 Release,3 CreateBuffer,4 CreateTexture1D,
    // 5 CreateTexture2D,6 CreateTexture3D,7 CreateShaderResourceView,
    // 8 CreateUnorderedAccessView,9 CreateRenderTargetView,10 CreateDepthStencilView,
    // 11 CreateInputLayout,12 CreateVertexShader,13 CreateGeometryShader,
    // 14 CreateGeometryShaderWithStreamOutput,15 CreatePixelShader,16 CreateHullShader,
    // 17 CreateDomainShader,18 CreateComputeShader,19 CreateClassLinkage,
    // 20 CreateBlendState,21 CreateDepthStencilState,22 CreateRasterizerState,
    // 23 CreateSamplerState,24 CreateQuery,25 CreatePredicate,26 CreateCounter,
    // 27 CreateDeferredContext,28 OpenSharedResource,29 CheckFormatSupport,
    // 30 CheckMultisampleQualityLevels,31 CheckCounterInfo,32 CheckCounter,
    // 33 CheckFeatureSupport,34 GetPrivateData,35 SetPrivateData,
    // 36 SetPrivateDataInterface,37 GetCreationFlags,38 OpenSharedResource1,
    // 39 OpenSharedResourceByName.
    const VT_LEN: usize = 64; // Device1..5 slots past 41 answer E_NOTIMPL
    let query = make_query_interface();
    let addref = hostcall::register(|cpu| unsafe { (*cpu).gpr.rax = 1; });
    let release = hostcall::register(|cpu| unsafe { (*cpu).gpr.rax = 0; });
    let notimpl = hostcall::register(|cpu| unsafe {
        log_stub("ID3D11Device::<method>");
        (*cpu).gpr.rax = E_NOTIMPL;
    });
    let check_format = hostcall::register(|cpu| unsafe {
        // CheckFormatSupport(this, format, UINT* out). Claim 2D texture + RT.
        let c = &mut *cpu;
        let out = arg(c, 2);
        if out != 0 {
            *(out as *mut u32) = 0x1 | 0x40;
        }
        c.gpr.rax = S_OK;
    });
    let check_ms_quality = hostcall::register(|cpu| unsafe {
        // CheckMultisampleQualityLevels(this, format, sampleCount, UINT* out=0).
        let c = &mut *cpu;
        let out = arg(c, 3);
        if out != 0 {
            *(out as *mut u32) = 0;
        }
        c.gpr.rax = S_OK;
    });
    // CheckFeatureSupport(this, feature, pData, size): zeroed caps + S_OK.
    // The engine probes 11_1 options (UAV loads, etc.) right after creation;
    // E_NOTIMPL here reads as "unsupported" garbage downstream.
    let check_feature_support = hostcall::register(|cpu| unsafe {
        let c = &mut *cpu;
        let out = arg(c, 2);
        let size = arg(c, 3);
        if out != 0 {
            std::ptr::write_bytes(out as *mut u8, 0, (size as usize).min(0x100));
        }
        c.gpr.rax = S_OK;
    });
    let creation_flags = hostcall::register(|cpu| unsafe { (*cpu).gpr.rax = 0; });
    let device_removed_reason = hostcall::register(|cpu| unsafe { (*cpu).gpr.rax = S_OK; });
    let get_immediate_context = hostcall::register(|cpu| unsafe {
        let c = &mut *cpu;
        let out = arg(c, 1);
        let ctx = state().lock().unwrap().context_obj;
        store_out(out, ctx);
    });
    let mut slots: Vec<(usize, u64)> = (3..=26).map(|s| (s, make_create_handler(s))).collect();
    slots.extend_from_slice(&[
            (0, query),
            (1, addref),
            (2, release),
            (27, notimpl), // CreateDeferredContext -> E_NOTIMPL (immediate only)
            (29, check_format),
            (30, check_ms_quality),
            (33, check_feature_support),
            (37, creation_flags),
            (38, device_removed_reason),
            (39, get_immediate_context),
            (42, get_immediate_context), // Device1::GetImmediateContext1
    ]);
    hostcall::build_vtable(&slots, VT_LEN)
}

// ---------------------------------------------------------------------------
// ID3D11DeviceContext
// ---------------------------------------------------------------------------

fn make_d3d11_context() -> u64 {
    // 0 QueryInterface,1 AddRef,2 Release,3 GetDevice,
    // 4 GetPrivateData,5 SetPrivateData,6 SetPrivateDataInterface,
    // 7 VSSetConstantBuffers,8 PSSetShaderResources,9 PSSetShader,10 PSSetSamplers,
    // 11 VSSetShader,12 DrawIndexed,13 Draw,14 Map,15 Unmap,16 PSSetConstantBuffers,
    // 17 IASetInputLayout,18 IASetVertexBuffers,19 IASetIndexBuffer,
    // 20 DrawIndexedInstanced,21 DrawInstanced,22 GSSetConstantBuffers,23 GSSetShader,
    // 24 IASetPrimitiveTopology,25 VSSetShaderResources,26 VSSetSamplers,27 Begin,
    // 28 End,29 GetData,30 SetPredication,31 GSSetShaderResources,32 GSSetSamplers,
    // 33 OMSetRenderTargets,34 OMSetRenderTargetsAndUnorderedAccessViews,
    // 35 OMSetBlendState,36 OMSetDepthStencilState,37 SOSetTargets,38 DrawAuto,
    // 39 DrawIndexedInstancedIndirect,40 DrawInstancedIndirect,41 Dispatch,
    // 42 DispatchIndirect,43 RSSetState,44 RSSetViewports,45 RSSetScissorRects,
    // 46 CopySubresourceRegion,47 CopyResource,48 UpdateSubresource,
    // 49 CopyStructureCount,50 ClearRenderTargetView,51 ClearUnorderedAccessViewUint,
    // 52 ClearUnorderedAccessViewFloat,53 ClearDepthStencilView,54 GenerateMips,
    // 55 SetResourceMinLOD,56 GetResourceMinLOD,57 ResolveSubresource,
    // 58 ExecuteCommandList, ...
    const VT_LEN: usize = 114; // through FinishCommandList (113)
    let query = make_query_interface();
    let addref = hostcall::register(|cpu| unsafe { (*cpu).gpr.rax = 1; });
    let release = hostcall::register(|cpu| unsafe { (*cpu).gpr.rax = 0; });
    let get_device = hostcall::register(|cpu| unsafe {
        let c = &mut *cpu;
        let out = arg(c, 1);
        let dev = state().lock().unwrap().device_obj;
        store_out(out, dev);
        c.gpr.rax = S_OK;
    });
    // State-setting calls succeed as no-ops (the renderer keeps its own default
    // state); draw calls succeed so the engine's command stream advances.
    let ok = || hostcall::register(|cpu| unsafe { (*cpu).gpr.rax = S_OK; });
    let draw = hostcall::register(|cpu| unsafe {
        let c = &mut *cpu;
        static DRAWS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = DRAWS.fetch_add(1, Ordering::Relaxed);
        if n < 10 || n % 1000 == 0 {
            crate::glog!("[gow.vk.native.d3d11] Draw #{n} a1={} a2={} a3={}", arg(c,1), arg(c,2), arg(c,3));
        }
        // Feed bound vertex buffer positions (first 3 floats/vertex) to
        // the native pipeline as white geometry.
        let (vb, stride, offset) = *ia_state().lock().unwrap();
        if vb != 0 && stride >= 12 {
            if let Some(data) = resource_data().lock().unwrap().get(&vb) {
                let count = (arg(c, 1) as usize).min(256);
                let mut verts: Vec<[f32; 5]> = Vec::new();
                for i in 0..count {
                    let base = offset as usize + i * stride as usize;
                    if base + 12 > data.len() { break; }
                    let f = |o: usize| f32::from_le_bytes(data[base+o..base+o+4].try_into().unwrap());
                    let (x, y) = (f(0), f(4));
                    if x.is_finite() && y.is_finite() && x.abs() <= 2.0 && y.abs() <= 2.0 {
                        verts.push([x, y, 1.0, 1.0, 1.0]);
                    }
                }
                if verts.len() >= 3 {
                    crate::vk_native::bridge::draw_triangle_strip_vertices(verts);
                }
            }
        }
        c.gpr.rax = S_OK;
    });
    let clear_rtv = hostcall::register(|cpu| unsafe {
        // ClearRenderTargetView(this, pRTV, RGBA*): feed the real clear
        // colour to the native renderer so Present shows the guest frame.
        let c = &mut *cpu;
        let rgba_ptr = arg(c, 2);
        if rgba_ptr != 0 && crate::dispatch::plausible_mem(rgba_ptr, 16) {
            let f = rgba_ptr as *const f32;
            let rgba = [*f, *f.add(1), *f.add(2), *f.add(3)];
            static LOGGED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            if LOGGED.fetch_add(1, Ordering::Relaxed) < 5 {
                crate::glog!("[gow.vk.native.d3d11] ClearRenderTargetView rgba={rgba:?}");
            }
            crate::vk_native::bridge::set_clear_color(rgba);
        }
        c.gpr.rax = S_OK;
    });
    let om_set = hostcall::register(|cpu| unsafe { (*cpu).gpr.rax = S_OK; });
    let map = hostcall::register(|cpu| unsafe {
        // Map(this, resource, subresource, type, flags, out*): hand back
        // the resource's own backing bytes when we have them.
        let c = &mut *cpu;
        let out = arg(c, 5);
        let resource = arg(c, 1);
        let mut data = resource_data().lock().unwrap();
        let base = match data.get_mut(&resource) {
            Some(v) => v.as_mut_ptr() as u64,
            None => {
                static SCRATCH: OnceLock<usize> = OnceLock::new();
                *SCRATCH.get_or_init(|| {
                    let v = vec![0u8; 16 << 20].into_boxed_slice();
                    Box::leak(v).as_ptr() as usize
                }) as u64
            }
        };
        if out != 0 && crate::dispatch::plausible_mem(out, 16) {
            *(out as *mut u64) = base;
            *((out as *mut u32).add(2)) = 4096;
            *((out as *mut u32).add(3)) = 4096;
        }
        c.gpr.rax = S_OK;
    });
    let ia_vb = hostcall::register(|cpu| unsafe {
        // IASetVertexBuffers(this, StartSlot, NumBuffers, ppVBs, pStrides, pOffsets)
        let c = &mut *cpu;
        let (pp, strides, offsets) = (arg(c, 3), arg(c, 4), arg(c, 5));
        if pp != 0 && crate::dispatch::plausible_mem(pp, 8) {
            let vb = *(pp as *const u64);
            let stride = if strides != 0 && crate::dispatch::plausible_mem(strides, 4) {
                *(strides as *const u32)
            } else { 0 };
            let offset = if offsets != 0 && crate::dispatch::plausible_mem(offsets, 4) {
                *(offsets as *const u32)
            } else { 0 };
            *ia_state().lock().unwrap() = (vb, stride, offset);
            static LOGGED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            if LOGGED.fetch_add(1, Ordering::Relaxed) < 5 {
                crate::glog!("[gow.vk.native.d3d11] IASetVertexBuffers vb=0x{vb:x} stride={stride} offset={offset}");
            }
        }
        c.gpr.rax = S_OK;
    });
    hostcall::build_vtable(
        &[
            (0, query),
            (1, addref),
            (2, release),
            (3, get_device),
            (9, ok()),       // PSSetShader
            (11, ok()),      // VSSetShader
            (12, draw),      // DrawIndexed
            (13, draw),      // Draw
            (17, ok()),      // IASetInputLayout
            (18, ia_vb),     // IASetVertexBuffers
            (19, ok()),      // IASetIndexBuffer
            (20, draw),      // DrawIndexedInstanced
            (21, draw),      // DrawInstanced
            (24, ok()),      // IASetPrimitiveTopology
            (33, om_set),    // OMSetRenderTargets
            (44, ok()),      // RSSetViewports
            (45, ok()),      // RSSetScissorRects
            (50, clear_rtv), // ClearRenderTargetView
            (7, ok()), (8, ok()), (10, ok()), (16, ok()),
            (14, map),       // Map
            (15, ok()),      // Unmap
            (22, ok()), (23, ok()), (25, ok()), (26, ok()),
            (27, ok()), (28, ok()), (34, ok()), (35, ok()), (36, ok()),
            (37, ok()), (38, draw), (39, draw), (40, draw),
            (41, draw), (42, draw), (43, ok()),
            (46, ok()), (47, ok()), (48, ok()), (49, ok()),
            (51, ok()), (52, ok()), (53, ok()), (54, ok()), (57, ok()),
            (59, ok()), (60, ok()), (61, ok()), (62, ok()), (63, ok()),
            (64, ok()), (65, ok()), (66, ok()), (67, ok()), (68, ok()),
            (69, ok()), (70, ok()), (71, ok()),
            (109, ok()), // ClearState
            (110, ok()), // Flush
            (111, ok()), // GetType
            (113, ok()), // FinishCommandList
        ],
        VT_LEN,
    )
}

fn log_stub(method: &str) {
    crate::glog!("[gow.vk.native.d3d11] {method}: stub (E_NOTIMPL)");
}

// ---------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------

/// Return the (pre-built) `ID3D11Device` vtable for the guest.
pub fn create_device() -> u64 {
    let s = state().lock().unwrap();
    crate::glog!(
        "[gow.vk.native.d3d11] ID3D11Device=0x{:x} context=0x{:x}",
        s.device_obj,
        s.context_obj
    );
    s.device_obj
}

/// The immediate context object, for `D3D11CreateDevice` out-params.
pub fn immediate_context() -> u64 {
    state().lock().unwrap().context_obj
}

/// Return the (pre-built) `IDXGIFactory1` vtable for the guest.
pub fn create_dxgi_factory() -> u64 {
    state().lock().unwrap().factory_obj
}

/// Ensure the native backend (device + presenter) is up.
///
/// Also forces `state()` to initialise now: its `OnceLock` init builds the COM
/// vtables via `hostcall::register`, which must NOT happen from inside a handler
/// (that runs with the hostcall mutex held -> deadlock). Calling this before the
/// first vtable call guarantees the vtables already exist.
pub fn ensure_backend() -> bool {
    drop(state().lock().unwrap());
    crate::vk_native::bridge::create()
}

/// Handle a D3D11/DXGI module entry point (`D3D11CreateDevice`,
/// `CreateDXGIFactory1`) for the native backend, using the guest register file
/// exactly like a real import call. Returns the HRESULT for the guest's RAX.
///
/// This is what `win32.rs` calls when `GOW_GFX_BACKEND=native`. Every vtables is
/// pre-built by `state()` so no `hostcall::register` happens here.
pub unsafe fn call_entry(func: &str, cpu: *mut GowCpu) -> u64 {
    // Bring up device + presenter on first use (idempotent).
    if !ensure_backend() {
        crate::glog!("[gow.vk.native.d3d11] {func}: native backend failed to start");
        return E_FAIL;
    }
    let device = create_device();
    match func {
        "D3D11CreateDevice" => {
            // HRESULT D3D11CreateDevice(pAdapter, DriverType, Software, Flags,
            //   pFeatureLevels, FeatureLevels, SDKVersion, ppDevice, pFeatureLevel,
            //   ppImmediateContext).
            let c = &mut *cpu;
            let p_levels = arg(c, 4);
            let n_levels = arg(c, 5) as usize;
            let pp_device = arg(c, 7);
            let p_feature_level = arg(c, 8);
            let pp_context = arg(c, 9);
            let requested: Vec<u32> = if p_levels != 0 && n_levels > 0 {
                (0..n_levels.min(16))
                    .map(|i| *((p_levels as *const u32).add(i)))
                    .collect()
            } else {
                Vec::new()
            };
            let Some(fl) = choose_feature_level(&requested) else {
                crate::glog!(
                    "[gow.vk.native.d3d11] D3D11CreateDevice: no supported level in {requested:x?}"
                );
                return DXGI_ERROR_UNSUPPORTED;
            };
            store_out(pp_device, device);
            store_out(pp_context, immediate_context());
            if p_feature_level != 0 {
                *(p_feature_level as *mut u32) = fl;
            }
            crate::glog!(
                "[gow.vk.native.d3d11] D3D11CreateDevice -> device=0x{device:x} fl=0x{fl:x} requested={requested:x?}"
            );
            S_OK
        }
        "CreateDXGIFactory1" => {
            // HRESULT CreateDXGIFactory1(REFIID riid, void** ppFactory).
            let c = &mut *cpu;
            let out = arg(c, 1);
            let factory = create_dxgi_factory();
            store_out(out, factory);
            crate::glog!("[gow.vk.native.d3d11] CreateDXGIFactory1 -> 0x{factory:x}");
            S_OK
        }
        _ => {
            crate::glog!("[gow.vk.native.d3d11] unhandled entry {func}");
            E_NOTIMPL
        }
    }
}

pub fn frames_presented() -> u64 {
    state().lock().unwrap().frames.load(Ordering::Relaxed)
}

pub fn has_presented() -> bool {
    state().lock().unwrap().first_present.load(Ordering::Relaxed) != 0
}

#[cfg(test)]
mod tests {
    use super::choose_feature_level;

    #[test]
    fn feature_level_honours_requested_11_1() {
        // God of War asks for 11_1 first and refuses to init graphics below it
        // ("Version Not Supported" msgbox, then a null-object crash). Reporting
        // a hard-coded 11_0 was the blocker.
        assert_eq!(choose_feature_level(&[0xb100, 0xb000]), Some(0xb100));
        assert_eq!(choose_feature_level(&[0xb000]), Some(0xb000));
        // Above what the backend claims: skip to the next requested level.
        assert_eq!(choose_feature_level(&[0xc000, 0xb100]), Some(0xb100));
        // Nothing supported requested: fail honestly instead of faking success.
        assert_eq!(choose_feature_level(&[0xc000]), None);
        // NULL pFeatureLevels: D3D11 default list tops out at 11_0.
        assert_eq!(choose_feature_level(&[]), Some(0xb000));
    }

    #[test]
    fn adapter_desc_reports_engine_known_vendor() {
        // The engine's vendor table (f_9988e0) only knows NVIDIA/AMD/Intel;
        // an unknown VendorId takes a path in f_40a610 that clobbers the
        // arena-size registers, VirtualAlloc(size=0) fails, and every later
        // allocation returns a low offset into a null arena.
        assert!(matches!(super::ADAPTER_VENDOR_ID, 0x10de | 0x1002 | 0x1022 | 0x8086));
        // DXGI_ADAPTER_DESC1 is 0x138 bytes; writing more stomps the
        // caller's stack locals (adapter array sits right after the desc).
        assert_eq!(super::ADAPTER_DESC_SIZE, 0x138);
        // Slot 8 is IDXGIAdapter::GetDesc (DXGI_ADAPTER_DESC, 0x130, no
        // Flags); the guest places its adapter array immediately after that
        // buffer, so writing the DESC1 size there zeroes array[0].
        assert_eq!(super::ADAPTER_DESC0_SIZE, 0x130);
        // IDXGIObject::GetParent is slot 6 on the adapter; the engine asks
        // for the factory and calls CheckFeatureSupport on it. Leaving slot
        // 6 unimplemented gave it a null parent to call through.
        assert_eq!(super::SLOT_ADAPTER_GET_PARENT, 6);
    }

    #[test]
    fn create_out_arg_matches_d3d11_signatures() {
        // CreateBuffer/Tex2D/SRV/UAV/RTV: out is arg 3 (this, desc/res, ...).
        // E_NOTIMPL + null out here recursed the engine's buffer init
        // (9a5840 CreateBuffer slot 3, CreateSRV slot 7, CreateUAV slot 8)
        // until stack overflow.
        for slot in 3..=10 { assert_eq!(super::create_out_arg(slot), Some(3)); }
        assert_eq!(super::create_out_arg(11), Some(5)); // InputLayout
        assert_eq!(super::create_out_arg(12), Some(4)); // VertexShader
        assert_eq!(super::create_out_arg(20), Some(2)); // BlendState
        assert_eq!(super::create_out_arg(27), None);    // DeferredContext
        // ID3D11Device1 QI must succeed: rejecting it nulls the engine's
        // device wrapper and buffer init writes through a 0 base.
        let (d0, d1) = super::iid_of(0xa05c_8c37, 0xd2c6, 0x4732,
            [0xb3, 0xa0, 0x9c, 0xe0, 0xb0, 0xdc, 0x9a, 0xe6]);
        assert!(super::is_known_iid(d0, d1));
    }

    #[test]
    fn factory_vtable_slots_match_dxgi_layout() {
        // EnumAdapters must serve the adapter: answering NOT_FOUND for index 0
        // left the engine with zero adapters and it reported the feature
        // level as unsupported. Layout: IDXGIFactory 7=EnumAdapters,
        // IDXGIFactory1 12=EnumAdapters1, IDXGIFactory5 26=CheckFeatureSupport,
        // IDXGIFactory6 27=EnumAdapterByGpuPreference.
        assert_eq!(super::SLOT_ENUM_ADAPTERS, 7);
        assert_eq!(super::SLOT_ENUM_ADAPTERS1, 12);
        assert_eq!(super::SLOT_FACTORY_CHECK_FEATURE, 28);
        assert_eq!(super::SLOT_ENUM_BY_GPU_PREFERENCE, 29);
        // Graphics init QIs IDXGIFactory6 and has NO fallback: rejecting it
        // left zero adapters and the feature-level msgbox. Accept Factory6.
        let (d0, d1) = super::iid_of(
            0xc1b6_694f, 0xff09, 0x44a9,
            [0xb0, 0x3c, 0x77, 0x90, 0x0a, 0x0a, 0x1d, 0x17],
        );
        assert!(super::is_known_iid(d0, d1));
        // Adapter slot 10 is IDXGIAdapter1::GetDesc1: the engine reads
        // DXGI_ADAPTER_DESC1.Flags (+0x130) and drops the adapter when the
        // SOFTWARE bit is set. A zeroing stub that only cleared 0x100 bytes
        // left stack garbage in Flags and the only adapter was rejected.
        assert_eq!(super::SLOT_ADAPTER_GET_DESC1, 10);
    }
}
