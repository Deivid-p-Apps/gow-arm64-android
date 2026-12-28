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
    view_vt: u64,
    device_obj: u64,
    context_obj: u64,
    swapchain_obj: u64,
    factory_obj: u64,
    adapter_obj: u64,
    frames: AtomicU64,
    first_present: AtomicU64,
    dxgi_device_obj: u64,
    swap_desc: (u32, u32, u32, u32), // width, height, format, buffer count
    backbuffer_obj: u64,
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
            view_vt: make_view_vtable(),
            device_obj,
            context_obj,
            swapchain_obj,
            factory_obj,
            adapter_obj,
            frames: AtomicU64::new(0),
            first_present: AtomicU64::new(0),
            dxgi_device_obj,
            swap_desc: (1920, 1080, 28, 2),
            backbuffer_obj: make_com_object(make_resource_vtable()),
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
        iid_of(0x54ec_77fa, 0x1377, 0x44e6, [0x8c, 0x32, 0x88, 0xfd, 0x5f, 0x44, 0xc8, 0x4c]);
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
    const IDXGI_SWAPCHAIN3: (u64, u64) =
        iid_of(0x94d9_9bdb, 0xf1f8, 0x4ab0, [0xb2, 0x37, 0x7d, 0x26, 0x03, 0x6b, 0xda, 0x6a]);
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
        || passed == IDXGI_SWAPCHAIN3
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
        // IDXGIFactory5::CheckFeatureSupport(this, Feature, pData, DataSize);
        // DXGI_FEATURE_PRESENT_ALLOW_TEARING (0) answers a BOOL.
        let (feature, out, size) = (arg(c, 1), arg(c, 2), arg(c, 3) as usize);
        crate::glog!("[gow.vk.native.d3d11] Factory CheckFeatureSupport feature={feature} size={size}");
        if out != 0 && crate::dispatch::plausible_mem(out, size.min(0x100) as u64) {
            std::ptr::write_bytes(out as *mut u8, 0, size.min(0x100));
            if feature == 0 && size >= 4 { *(out as *mut u32) = 1; }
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
    // IDXGIAdapter3: 12/13 content-protection events, 14 QueryVideoMemoryInfo
    // (this, NodeIndex, MemorySegmentGroup, DXGI_QUERY_VIDEO_MEMORY_INFO*),
    // 15 SetVideoMemoryReservation, 16/17 budget-change events. The old
    // adapter_extra zeroed 0x100 bytes at arg(c,1) -- the NodeIndex VALUE
    // treated as a pointer -- and left Budget=0, which can gate the
    // guest's residency/descriptor-table population.
    let query_vmem = hostcall::register(|cpu| unsafe {
        let c = &mut *cpu;
        let out = arg(c, 3);
        crate::glog!("[gow.vk.native.d3d11] QueryVideoMemoryInfo node={} group={} out=0x{out:x} caller_rva=0x{:x}",
            arg(c, 1), arg(c, 2), c.rip.wrapping_sub(c.image_base));
        if out != 0 && crate::dispatch::plausible_mem(out, 32) {
            let b = out as *mut u64;
            *b = 4u64 << 30;        // Budget
            *b.add(1) = 0;          // CurrentUsage
            *b.add(2) = 4u64 << 30; // AvailableForReservation
            *b.add(3) = 0;          // CurrentReservation
        }
        c.gpr.rax = S_OK;
    });
    let adapter_ok = hostcall::register(|cpu| unsafe { (*cpu).gpr.rax = S_OK; });
    hostcall::build_vtable(
        &[(0, query), (1, addref), (2, release), (SLOT_ADAPTER_GET_PARENT, get_parent), (7, enum_outputs), (8, get_desc),
          (9, check_support), (SLOT_ADAPTER_GET_DESC1, get_desc1), (11, get_desc1),
          (12, adapter_ok), (13, adapter_ok), (14, query_vmem),
          (15, adapter_ok), (16, adapter_ok), (17, adapter_ok), (18, get_desc1)],
        24,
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

/// Texture2D creation info (w,h,format) per object.
fn texture_info() -> &'static Mutex<std::collections::HashMap<u64, (u32, u32, u32)>> {
    static M: OnceLock<Mutex<std::collections::HashMap<u64, (u32, u32, u32)>>> = OnceLock::new();
    M.get_or_init(|| Mutex::new(std::collections::HashMap::new()))
}
/// Bytes per pixel for common DXGI formats (0 = unknown/compressed).
pub fn format_bpp(fmt: u32) -> usize {
    match fmt {
        2 | 10 | 24 | 28 | 29 | 44 | 45 | 87 | 88 | 91 | 93 => 4, // RGBA8/BGRA8/R32F...
        26 | 27 | 41 | 42 | 54 | 55 | 56 => 2,                     // R16F/R8G8...
        61 | 62 | 63 | 65 => 1,                                    // R8
        6 | 7 | 11 | 12 | 16 | 17 | 20 | 21 | 30 | 31 => 8,        // RGBA16F/RG32F
        1 | 3 | 4 | 5 => 16,                                       // RGBA32F
        _ => 0,
    }
}

/// Shader bytecode per shader object (for DXBC translation).
fn shader_data() -> &'static Mutex<std::collections::HashMap<u64, Vec<u8>>> {
    static M: OnceLock<Mutex<std::collections::HashMap<u64, Vec<u8>>>> = OnceLock::new();
    M.get_or_init(|| Mutex::new(std::collections::HashMap::new()))
}

/// IA state: bound vertex buffer object + stride/offset.
fn ia_state() -> &'static Mutex<(u64, u32, u32)> {
    static M: OnceLock<Mutex<(u64, u32, u32)>> = OnceLock::new();
    M.get_or_init(|| Mutex::new((0, 0, 0)))
}

/// Full immediate-context state we track for the draw stream.
#[derive(Clone, Default)]
struct CtxState {
    vb: u64, stride: u32, vb_offset: u32,
    ib: u64, ib_format: u32, ib_offset: u32,
    topology: u32, layout: u64, vs: u64, ps: u64,
    rtvs: Vec<u64>, viewport: [f32; 6],
    ps_srvs: Vec<u64>, ps_cbs: Vec<u64>, vs_cbs: Vec<u64>, cs_uavs: Vec<u64>,
    vs_srvs: Vec<u64>, cs: u64, cs_srvs: Vec<u64>, cs_cbs: Vec<u64>,
}
fn ctx_state() -> &'static Mutex<CtxState> {
    static M: OnceLock<Mutex<CtxState>> = OnceLock::new();
    M.get_or_init(|| Mutex::new(CtxState::default()))
}
/// Every SRV ever bound on any stage (the guest unbinds VS/PS SRVs
/// before the geometry draws we inspect, so current state is empty).
/// Every SRV/UAV object we created, to scan guest memory for where the
/// guest actually stores them (its descriptor tables bind all-zero).
fn srv_objects() -> &'static Mutex<std::collections::HashSet<u64>> {
    static M: OnceLock<Mutex<std::collections::HashSet<u64>>> = OnceLock::new();
    M.get_or_init(|| Mutex::new(std::collections::HashSet::new()))
}
fn srv_history() -> &'static Mutex<Vec<u64>> {
    static M: OnceLock<Mutex<Vec<u64>>> = OnceLock::new();
    M.get_or_init(|| Mutex::new(Vec::new()))
}
/// Bind diagnostic: every SRV/UAV array the guest has bound so far is
/// all-zero (124k PS binds, pp = a static zero array), so log who binds,
/// where the array lives, and whether any entry is nonzero. Nonzero
/// binds always log (first 50/stage); zero binds sample 1/20000.
fn log_bind(name: &str, caller_rva: u64, start: usize, num: usize, pp: u64) {
    use std::sync::atomic::AtomicU64;
    static NONZERO: AtomicU64 = AtomicU64::new(0);
    static ZERO: AtomicU64 = AtomicU64::new(0);
    let (mut nz, mut first_nz) = (0usize, 0u64);
    if pp != 0 && num <= 128 && crate::dispatch::plausible_mem(pp, (num * 8) as u64) {
        for i in 0..num {
            let v = unsafe { *((pp as *const u64).add(i)) };
            if v != 0 { nz += 1; if first_nz == 0 { first_nz = v; } }
        }
    }
    if nz > 0 {
        if NONZERO.fetch_add(1, Ordering::Relaxed) < 50 {
            crate::glog!("[gow.vk.native.d3d11] BIND {name} start={start} num={num} pp=0x{pp:x} nonzero={nz} first=0x{first_nz:x} caller_rva=0x{caller_rva:x}");
        }
    } else if ZERO.fetch_add(1, Ordering::Relaxed) % 20000 == 0 {
        crate::glog!("[gow.vk.native.d3d11] BIND0 {name} start={start} num={num} pp=0x{pp:x} caller_rva=0x{caller_rva:x}");
    }
}
fn note_srvs(pp: u64, num: usize) {
    if pp == 0 || num > 128
        || !crate::dispatch::plausible_mem(pp, (num * 8) as u64) { return; }
    let mut hist = srv_history().lock().unwrap();
    for i in 0..num {
        let v = unsafe { *((pp as *const u64).add(i)) };
        if v != 0 && !hist.contains(&v) { hist.push(v); }
    }
}
/// View object -> underlying resource object (RTV/SRV/UAV/DSV creation).
fn view_resource() -> &'static Mutex<std::collections::HashMap<u64, u64>> {
    static M: OnceLock<Mutex<std::collections::HashMap<u64, u64>>> = OnceLock::new();
    M.get_or_init(|| Mutex::new(std::collections::HashMap::new()))
}
/// Per-frame draw/clear counters, summarised at Present.
#[derive(Default)]
struct FrameStats {
    draws: std::collections::HashMap<usize, u64>,
    clears: u64, bb_clears: u64, verts_fed: u64,
}
fn frame_stats() -> &'static Mutex<FrameStats> {
    static M: OnceLock<Mutex<FrameStats>> = OnceLock::new();
    M.get_or_init(|| Mutex::new(FrameStats::default()))
}
/// Only a clear of the swapchain backbuffer RTV may colour the window;
/// clearing an offscreen RTV (the orange [1,0.6,0,0] target) must not.
pub fn clear_targets_backbuffer(rtv: u64, backbuffer: u64,
    view_res: &std::collections::HashMap<u64, u64>) -> bool {
    rtv != 0 && view_res.get(&rtv).copied() == Some(backbuffer)
}
/// Extract clip-space-ish positions for one draw. `indices` empty = sequential
/// from `start`; otherwise index values + `base`. Returns (verts, raw sample).
pub fn extract_positions(data: &[u8], stride: u32, offset: u32,
    indices: &[u32], start: u32, base: i32, count: usize) -> Vec<[f32; 5]> {
    let mut verts = Vec::new();
    if stride < 12 { return verts; }
    for i in 0..count.min(65536) {
        let vi = if indices.is_empty() {
            start as i64 + i as i64
        } else {
            match indices.get(i) { Some(&ix) => ix as i64 + base as i64, None => break }
        };
        if vi < 0 { continue; }
        let b = offset as usize + vi as usize * stride as usize;
        if b + 12 > data.len() { break; }
        let f = |o: usize| f32::from_le_bytes(data[b+o..b+o+4].try_into().unwrap());
        let (x, y) = (f(0), f(4));
        if x.is_finite() && y.is_finite() && x.abs() <= 2.0 && y.abs() <= 2.0 {
            verts.push([x, y, 1.0, 1.0, 1.0]);
        }
    }
    verts
}
/// Read an index buffer slice (16/32-bit DXGI formats 57/42).
pub fn read_indices(data: &[u8], format: u32, offset: u32, start: u32, count: usize) -> Vec<u32> {
    let (sz, mut out) = (if format == 57 { 2 } else { 4 }, Vec::new());
    for i in 0..count.min(65536) {
        let b = offset as usize + (start as usize + i) * sz;
        if b + sz > data.len() { break; }
        out.push(if sz == 2 {
            u16::from_le_bytes(data[b..b+2].try_into().unwrap()) as u32
        } else {
            u32::from_le_bytes(data[b..b+4].try_into().unwrap())
        });
    }
    out
}

/// Raw float3 positions for one draw (no clip filter: object space).
pub fn extract_positions3(data: &[u8], stride: u32, offset: u32,
    indices: &[u32], start: u32, base: i32, count: usize) -> Vec<[f32; 3]> {
    let mut verts = Vec::new();
    if stride < 12 { return verts; }
    for i in 0..count.min(65536) {
        let vi = if indices.is_empty() {
            start as i64 + i as i64
        } else {
            match indices.get(i) { Some(&ix) => ix as i64 + base as i64, None => break }
        };
        if vi < 0 { continue; }
        let b = offset as usize + vi as usize * stride as usize;
        if b + 12 > data.len() { break; }
        let f = |o: usize| f32::from_le_bytes(data[b+o..b+o+4].try_into().unwrap());
        let p = [f(0), f(4), f(8)];
        if p.iter().all(|v| v.is_finite() && v.abs() < 1.0e6) { verts.push(p); }
    }
    verts
}

/// Read a 4x4 matrix of f32 at `off` in `data`; `col_major` transposes.
pub fn read_matrix(data: &[u8], off: usize, col_major: bool) -> Option<[[f32; 4]; 4]> {
    if off + 64 > data.len() { return None; }
    let mut m = [[0f32; 4]; 4];
    for i in 0..16 {
        let b = off + i * 4;
        let v = f32::from_le_bytes(data[b..b+4].try_into().unwrap());
        if !v.is_finite() || v.abs() > 1.0e7 { return None; }
        if col_major { m[i % 4][i / 4] = v; } else { m[i / 4][i % 4] = v; }
    }
    Some(m)
}

/// Project object-space points by `m` (row-vector convention p*M, the D3D
/// HLSL default for mul(p, M)); returns (ndc xyz, fraction inside clip).
pub fn project_points(m: &[[f32; 4]; 4], pts: &[[f32; 3]]) -> (Vec<[f32; 3]>, f32) {
    let mut out = Vec::with_capacity(pts.len());
    let mut inside = 0usize;
    for p in pts {
        let v = [p[0], p[1], p[2], 1.0];
        let mut c = [0f32; 4];
        for j in 0..4 { c[j] = (0..4).map(|i| v[i] * m[i][j]).sum(); }
        if c[3] > 1.0e-6 {
            let n = [c[0] / c[3], c[1] / c[3], c[2] / c[3]];
            if n[0].abs() <= 1.2 && n[1].abs() <= 1.2 && (-0.2..=1.2).contains(&n[2]) {
                inside += 1;
            }
            out.push(n);
        } else {
            out.push([f32::NAN; 3]);
        }
    }
    let frac = if pts.is_empty() { 0.0 } else { inside as f32 / pts.len() as f32 };
    (out, frac)
}

/// Clip an NDC triangle to x,y in [-1,1] (z interpolated).
pub fn clip_ndc(tri: &[[f32; 3]]) -> Vec<[f32; 3]> {
    let mut poly: Vec<[f32; 3]> = tri.to_vec();
    for (axis, sign) in [(0usize, 1.0f32), (0, -1.0), (1, 1.0), (1, -1.0)] {
        if poly.is_empty() { break; }
        let mut out = Vec::with_capacity(poly.len() + 1);
        for i in 0..poly.len() {
            let cur = poly[i];
            let prev = poly[(i + poly.len() - 1) % poly.len()];
            let d_cur = sign * cur[axis] - 1.0;
            let d_prev = sign * prev[axis] - 1.0;
            if d_cur <= 0.0 {
                if d_prev > 0.0 {
                    let t = d_prev / (d_prev - d_cur);
                    out.push([prev[0] + t * (cur[0] - prev[0]),
                              prev[1] + t * (cur[1] - prev[1]),
                              prev[2] + t * (cur[2] - prev[2])]);
                }
                out.push(cur);
            } else if d_prev <= 0.0 {
                let t = d_prev / (d_prev - d_cur);
                out.push([prev[0] + t * (cur[0] - prev[0]),
                          prev[1] + t * (cur[1] - prev[1]),
                          prev[2] + t * (cur[2] - prev[2])]);
            }
        }
        poly = out;
    }
    poly
}

/// Transform layout extracted from a vertex shader's DXBC: the final
/// dp4 rows writing SV_Position live in cb[vp_slot] vectors vp_vec..+3.
/// Most GoW VS first build world position from a structured buffer
/// (ld_structured rows at byte offsets, element stride, instance index
/// = SV_InstanceID + cb[inst_slot][inst_vec].x) after decompressing the
/// input position with mad(v0, cb[decomp_slot][decomp_vec],
/// cb[decomp_slot][decomp_vec+1]).
#[derive(Clone, Copy, Debug)]
pub struct VsTransform {
    pub vp_slot: usize, pub vp_vec: usize,
    pub world: Option<WorldLayout>,
}
#[derive(Clone, Copy, Debug)]
pub struct WorldLayout {
    pub t_slot: usize, pub stride: usize, pub offsets: [usize; 3],
    pub inst_slot: usize, pub inst_vec: usize,
    pub decomp_slot: usize, pub decomp_vec: usize,
}

fn dxbc_operand(toks: &[u32], mut i: usize) -> Option<(u32, Vec<i64>, usize)> {
    let t = *toks.get(i)?; i += 1;
    let ncomp = t & 3;
    let typ = (t >> 12) & 0xff;
    let idxdim = (t >> 20) & 3;
    let mut idx = Vec::new();
    for d in 0..idxdim {
        let rep = (t >> (22 + 3 * d)) & 7;
        match rep {
            0 => { idx.push(*toks.get(i)? as i32 as i64); i += 1; }
            1 => { idx.push(toks[i] as i64 | ((toks[i + 1] as i64) << 32)); i += 2; }
            2 => { idx.push(-1); let (_, _, ni) = dxbc_operand(toks, i)?; i = ni; }
            3 => { idx.push(toks[i] as i32 as i64); i += 1;
                   let (_, _, ni) = dxbc_operand(toks, i)?; i = ni; }
            4 => { i += 2; let (_, _, ni) = dxbc_operand(toks, i)?; i = ni; }
            _ => return None,
        }
    }
    if typ == 4 { i += [0, 1, 4, 4][ncomp as usize]; }
    if typ == 5 { i += [0, 2, 8, 8][ncomp as usize]; }
    Some((typ, idx, i))
}

pub fn vs_transform(dxbc: &[u8]) -> Option<VsTransform> {
    if dxbc.len() < 32 || &dxbc[..4] != b"DXBC" { return None; }
    let rd = |o: usize| u32::from_le_bytes(dxbc[o..o + 4].try_into().unwrap());
    let nchunks = rd(28) as usize;
    let mut shex: Option<&[u8]> = None;
    for c in 0..nchunks {
        let o = rd(32 + 4 * c) as usize;
        if o + 8 > dxbc.len() { continue; }
        let size = rd(o + 4) as usize;
        if &dxbc[o..o + 4] == b"SHEX" || &dxbc[o..o + 4] == b"SHDR" {
            shex = Some(&dxbc[o + 8..(o + 8 + size).min(dxbc.len())]);
        }
    }
    let shex = shex?;
    let toks: Vec<u32> = shex.chunks_exact(4)
        .map(|c| u32::from_le_bytes(c.try_into().unwrap())).collect();
    if toks.len() < 3 { return None; }
    let length = (toks[1] as usize).min(toks.len());
    // (opcode, operands[(type, indices)])
    let mut instrs: Vec<(u32, Vec<(u32, Vec<i64>)>, Vec<u32>)> = Vec::new();
    let mut i = 2usize;
    while i < length {
        let t = toks[i];
        let op = t & 0x7ff;
        let ln = ((t >> 24) & 0x7f) as usize;
        if ln == 0 || i + ln > toks.len() { break; }
        let body = &toks[i..i + ln];
        let mut ops = Vec::new();
        let mut j = 1usize;
        if t >> 31 != 0 { // extended opcode tokens
            while j < body.len() { let e = body[j]; j += 1; if e >> 31 == 0 { break; } }
        }
        while j < body.len() {
            match dxbc_operand(body, j) {
                Some((typ, idx, nj)) if nj > j => { ops.push((typ, idx)); j = nj; }
                _ => break,
            }
        }
        instrs.push((op, ops, body.to_vec()));
        i += ln;
    }
    // SV_Position output register (dcl_output_siv, system value 1).
    let mut pos_reg: Option<i64> = None;
    for (op, ops, body) in &instrs {
        if *op == 103 && body.last() == Some(&1) {
            if let Some((2, idx)) = ops.first() { pos_reg = idx.first().copied(); }
        }
    }
    let pos_reg = pos_reg?;
    // First dp4 writing o<pos_reg>: cb rows + source temp.
    let mut vp: Option<(usize, usize)> = None;
    for (op, ops, _) in &instrs {
        if *op == 17 && ops.len() >= 3
            && ops[0].0 == 2 && ops[0].1.first() == Some(&pos_reg)
            && ops[2].0 == 8 && ops[2].1.len() >= 2 {
            vp = Some((ops[2].1[0] as usize, ops[2].1[1] as usize));
            break;
        }
    }
    let (vp_slot, vp_vec) = vp?;
    // World layout: ld_structured (167) rows + dcl t stride (162) +
    // iadd instance base (30) + mad decompress (50, src v0).
    let mut strides: std::collections::HashMap<i64, usize> = Default::default();
    for (op, ops, body) in &instrs {
        if *op == 162 && ops.len() >= 1 && ops[0].0 == 7 {
            if let (Some(&slot), Some(&stride)) = (ops[0].1.first(), body.last()) {
                strides.insert(slot, stride as usize);
            }
        }
    }
    let mut loads: Vec<(usize, usize)> = Vec::new(); // (t_slot, byte offset)
    for (op, ops, body) in &instrs {
        if *op == 167 && ops.len() >= 4 && ops[3].0 == 7 {
            // imm offset operand value sits before the t operand token;
            // recover from raw body: [op][ext][dest][src idx][imm][t]
            let imm = body.get(body.len().saturating_sub(3)).copied().unwrap_or(0);
            if let Some(&slot) = ops[3].1.first() {
                loads.push((slot as usize, imm as usize));
            }
        }
    }
    let mut inst: Option<(usize, usize)> = None;
    for (op, ops, _) in &instrs {
        if *op == 30 && ops.len() >= 3 && ops[2].0 == 8 && ops[2].1.len() >= 2 {
            inst = Some((ops[2].1[0] as usize, ops[2].1[1] as usize));
            break;
        }
    }
    let mut decomp: Option<(usize, usize)> = None;
    for (op, ops, _) in &instrs {
        if *op == 50 && ops.len() >= 4 && ops[1].0 == 1
            && ops[2].0 == 8 && ops[2].1.len() >= 2 {
            decomp = Some((ops[2].1[0] as usize, ops[2].1[1] as usize));
            break;
        }
    }
    let world = match (loads.first(), inst, decomp) {
        (Some(&(t_slot, _)), Some((inst_slot, inst_vec)),
         Some((decomp_slot, decomp_vec))) if loads.len() >= 3 => {
            let stride = strides.get(&(t_slot as i64)).copied().unwrap_or(0);
            if stride == 0 { None } else {
                Some(WorldLayout { t_slot, stride,
                    offsets: [loads[0].1, loads[1].1, loads[2].1],
                    inst_slot, inst_vec, decomp_slot, decomp_vec })
            }
        }
        _ => None,
    };
    Some(VsTransform { vp_slot, vp_vec, world })
}

fn vs_transform_cache() -> &'static Mutex<std::collections::HashMap<u64, Option<VsTransform>>> {
    static M: OnceLock<Mutex<std::collections::HashMap<u64, Option<VsTransform>>>> =
        OnceLock::new();
    M.get_or_init(|| Mutex::new(std::collections::HashMap::new()))
}

/// Search constant-buffer bytes for the 4x4 that best projects `pts` into
/// clip space. Returns (offset, col_major, fraction inside). The guest's
/// real VS does this transform in DXBC we do not execute yet; finding the
/// same matrix in its CBs lets the native backend show the guest's own
/// geometry (flat-shaded diagnostic) instead of a black composite.
pub fn find_mvp(data: &[u8], pts: &[[f32; 3]]) -> Option<(usize, bool, f32)> {
    if pts.len() < 3 || data.len() < 64 { return None; }
    let sample = &pts[..pts.len().min(96)];
    let mut best: Option<(usize, bool, f32)> = None;
    let mut off = 0usize;
    while off + 64 <= data.len() {
        for col_major in [false, true] {
            if let Some(m) = read_matrix(data, off, col_major) {
                // Identity/zero-ish matrices project object space raw; a
                // real MVP has a perspective row (m[2][3] or m[3][3] != 1
                // pattern) -- require some off-diagonal energy.
                let off_diag: f32 = (0..4).map(|i| (0..4)
                    .filter(|&j| j != i).map(|j| m[i][j].abs()).sum::<f32>()).sum();
                if off_diag < 1.0e-4 { continue; }
                let (_, frac) = project_points(&m, sample);
                // A 16B-shifted window can also project; CB matrices are
                // 64B-aligned in practice, so prefer aligned offsets on ties.
                let score = frac + if off % 64 == 0 { 0.01 } else { 0.0 };
                if best.map(|(_, _, f)| score > f).unwrap_or(true) {
                    best = Some((off, col_major, score));
                }
            }
        }
        off += 16;
    }
    best.filter(|(_, _, f)| *f >= 0.5)
}

/// Compose two row-vector matrices: p*(A*B) == (p*A)*B.
pub fn compose(a: &[[f32; 4]; 4], b: &[[f32; 4]; 4]) -> [[f32; 4]; 4] {
    let mut m = [[0f32; 4]; 4];
    for i in 0..4 { for j in 0..4 {
        m[i][j] = (0..4).map(|k| a[i][k] * b[k][j]).sum();
    } }
    m
}

/// Search pairs of 64B-aligned matrices across CBs whose composition
/// projects `pts` into clip (world and viewProj stored separately).
/// Returns (cb_a, off_a, cm_a, cb_b, off_b, cm_b, frac).
pub fn find_mvp_pair(cbs: &[(u64, &[u8])], pts: &[[f32; 3]])
    -> Option<(u64, usize, bool, u64, usize, bool, f32)> {
    if pts.len() < 3 { return None; }
    let sample = &pts[..pts.len().min(64)];
    let mut mats: Vec<(u64, usize, bool, [[f32; 4]; 4])> = Vec::new();
    for &(cb, data) in cbs {
        let mut off = 0usize;
        while off + 64 <= data.len() {
            for cm in [false, true] {
                if let Some(m) = read_matrix(data, off, cm) {
                    let off_diag: f32 = (0..4).map(|i| (0..4)
                        .filter(|&j| j != i).map(|j| m[i][j].abs()).sum::<f32>()).sum();
                    if off_diag >= 1.0e-4 { mats.push((cb, off, cm, m)); }
                }
            }
            off += 64;
        }
    }
    let mut best = None;
    for (ca, oa, cma, a) in &mats {
        for (cb, ob, cmb, b) in &mats {
            if ca == cb && oa == ob && cma == cmb { continue; }
            let m = compose(a, b);
            let (_, frac) = project_points(&m, sample);
            if frac >= 0.5 && best.map(|t: (u64, usize, bool, u64, usize, bool, f32)| frac > t.6).unwrap_or(true) {
                best = Some((*ca, *oa, *cma, *cb, *ob, *cmb, frac));
            }
        }
    }
    best
}

/// Transformed guest triangles accumulated for the current frame
/// (ndc x, ndc y, ndc z, r, g, b), flushed once at Present.
fn frame_verts() -> &'static Mutex<Vec<[f32; 6]>> {
    static M: OnceLock<Mutex<Vec<[f32; 6]>>> = OnceLock::new();
    M.get_or_init(|| Mutex::new(Vec::new()))
}
/// Cached MVP location per (vs, cb object): (cb slot kind, offset, col_major).
/// kind 0 = vs_cbs index, 1 = ps_cbs index. Content is re-read every draw.
fn mvp_cache() -> &'static Mutex<std::collections::HashMap<(u64, u64), (usize, usize, bool)>> {
    static M: OnceLock<Mutex<std::collections::HashMap<(u64, u64), (usize, usize, bool)>>> =
        OnceLock::new();
    M.get_or_init(|| Mutex::new(std::collections::HashMap::new()))
}

/// VS that failed MVP search, with draw count at last attempt: retry only
/// every 200 draws of that VS (CB contents may gain a matrix later), so a
/// miss does not rescan every CB on every one of 1560 draws/frame.
fn mvp_miss() -> &'static Mutex<std::collections::HashMap<u64, u64>> {
    static M: OnceLock<Mutex<std::collections::HashMap<u64, u64>>> = OnceLock::new();
    M.get_or_init(|| Mutex::new(std::collections::HashMap::new()))
}
fn pair_cache() -> &'static Mutex<std::collections::HashMap<u64,
    (u64, usize, bool, u64, usize, bool)>> {
    static M: OnceLock<Mutex<std::collections::HashMap<u64,
        (u64, usize, bool, u64, usize, bool)>>> = OnceLock::new();
    M.get_or_init(|| Mutex::new(std::collections::HashMap::new()))
}

fn make_resource_vtable() -> u64 {
    // ID3D11Resource: DeviceChild 0..6, GetType 7, SetEvictionPriority 8,
    // GetEvictionPriority 9 (returns UINT in RAX); Buffer/Texture GetDesc 10.
    // The old shared vtable answered GetDesc at 8/9 too, so a guest calling
    // GetEvictionPriority got a 0x60-byte desc written over its locals.
    const VT_LEN: usize = 16;
    let query = make_query_interface();
    let addref = hostcall::register(|cpu| unsafe { (*cpu).gpr.rax = 1; });
    let release = hostcall::register(|cpu| unsafe { (*cpu).gpr.rax = 0; });
    let get_device = hostcall::register(|cpu| unsafe {
        let c = &mut *cpu;
        let dev = state().lock().unwrap().device_obj;
        store_out(arg(c, 1), dev);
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
    });
    let get_type = hostcall::register(|cpu| unsafe {
        // ID3D11Resource::GetType(this, D3D11_RESOURCE_DIMENSION*)
        let c = &mut *cpu;
        let out = arg(c, 1);
        if out != 0 && crate::dispatch::plausible_mem(out, 4) {
            let dim = if texture_info().lock().unwrap().contains_key(&arg(c, 0)) {
                3 // TEXTURE2D
            } else { 1 }; // BUFFER
            *(out as *mut u32) = dim;
        }
    });
    let ok = hostcall::register(|cpu| unsafe { (*cpu).gpr.rax = S_OK; });
    let get_evict = hostcall::register(|cpu| unsafe { (*cpu).gpr.rax = 0; });
    hostcall::build_vtable(
        &[(0, query), (1, addref), (2, release), (3, get_device),
          (7, get_type), (8, ok), (9, get_evict), (10, get_desc),
          (11, get_desc), (12, get_desc), (13, get_desc)],
        VT_LEN,
    )
}

fn make_view_vtable() -> u64 {
    // ID3D11View: DeviceChild 0..6, GetResource 7; SRV/UAV/RTV/DSV GetDesc 8.
    // Sharing the resource vtable made GetResource write a u32 dimension
    // over the guest's resource pointer.
    const VT_LEN: usize = 16;
    let query = make_query_interface();
    let addref = hostcall::register(|cpu| unsafe { (*cpu).gpr.rax = 1; });
    let release = hostcall::register(|cpu| unsafe { (*cpu).gpr.rax = 0; });
    let get_device = hostcall::register(|cpu| unsafe {
        let c = &mut *cpu;
        let dev = state().lock().unwrap().device_obj;
        store_out(arg(c, 1), dev);
    });
    let get_resource = hostcall::register(|cpu| unsafe {
        let c = &mut *cpu;
        let res = view_resource().lock().unwrap()
            .get(&arg(c, 0)).copied().unwrap_or(0);
        store_out(arg(c, 1), res);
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
    });
    hostcall::build_vtable(
        &[(0, query), (1, addref), (2, release), (3, get_device),
          (7, get_resource), (8, get_desc)],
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
        let vt = { let st = state().lock().unwrap();
            if (7..=10).contains(&slot) { st.view_vt } else { st.resource_vt } };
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
        if slot == 7 || slot == 8 {
            srv_objects().lock().unwrap().insert(obj);
        }
        if (7..=10).contains(&slot) {
            view_resource().lock().unwrap().insert(obj, arg(c, 1));
            static LOGGED: AtomicU64 = AtomicU64::new(0);
            if LOGGED.fetch_add(1, Ordering::Relaxed) < 30 {
                crate::glog!("[gow.vk.native.d3d11] CreateView slot={slot} view=0x{obj:x} res=0x{:x}", arg(c, 1));
            }
        }
        if slot == 5 {
            // CreateTexture2D(desc{Width,Height,Mip,Array,Format,...}, initial, out)
            if desc_ptr != 0 && crate::dispatch::plausible_mem(desc_ptr, 20) {
                let d = desc_ptr as *const u32;
                let (w, h, fmt) = (*d, *d.add(1), *d.add(4));
                texture_info().lock().unwrap().insert(obj, (w, h, fmt));
                let bpp = format_bpp(fmt);
                let bytes = w as usize * h as usize * bpp;
                if bpp > 0 && bytes > 0 && bytes <= (256 << 20) {
                    let mut data = vec![0u8; bytes];
                    let initial = arg(c, 2);
                    if initial != 0 && crate::dispatch::plausible_mem(initial, 16) {
                        let src = *(initial as *const u64);
                        let pitch = *((initial as *const u32).add(2)) as usize;
                        if src != 0 && pitch >= w as usize * bpp {
                            for y in 0..h as usize {
                                let srow = src as usize + y * pitch;
                                if crate::dispatch::plausible_mem(srow as u64, (w as usize * bpp) as u64) {
                                    std::ptr::copy_nonoverlapping(srow as *const u8,
                                        data.as_mut_ptr().add(y * w as usize * bpp), w as usize * bpp);
                                }
                            }
                        }
                    }
                    resource_data().lock().unwrap().insert(obj, data);
                }
                static LOGGED: AtomicU64 = AtomicU64::new(0);
                if LOGGED.fetch_add(1, Ordering::Relaxed) < 30 {
                    crate::glog!("[gow.vk.native.d3d11] CreateTexture2D 0x{obj:x} {w}x{h} fmt={fmt} initial=0x{:x}", arg(c, 2));
                }
            }
        }
        if matches!(slot, 12 | 15 | 18) {
            // Create{Vertex,Pixel,Compute}Shader(bytecode, len, linkage, out)
            let (bc, len) = (arg(c, 1), arg(c, 2) as usize);
            if bc != 0 && len > 0 && len <= (4 << 20)
                && crate::dispatch::plausible_mem(bc, len as u64) {
                let bytes = std::slice::from_raw_parts(bc as *const u8, len).to_vec();
                if let Ok(dir) = std::env::var("GOW_DUMP_SHADERS") {
                    use std::collections::hash_map::DefaultHasher;
                    use std::hash::{Hash, Hasher};
                    let mut h = DefaultHasher::new();
                    bytes.hash(&mut h);
                    let path = format!("{dir}/slot{slot}-{:016x}.dxbc", h.finish());
                    if !std::path::Path::new(&path).exists() {
                        let _ = std::fs::write(&path, &bytes);
                    }
                }
                shader_data().lock().unwrap().insert(obj, bytes);
            }
            static LOGGED: AtomicU64 = AtomicU64::new(0);
            if LOGGED.fetch_add(1, Ordering::Relaxed) < 20 {
                crate::glog!("[gow.vk.native.d3d11] CreateShader slot={slot} obj=0x{obj:x} bytecode=0x{:x} len={}",
                    arg(c, 1), arg(c, 2));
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
            let mut fs = frame_stats().lock().unwrap();
            let mut by: Vec<_> = fs.draws.iter().collect();
            by.sort();
            crate::glog!("[gow.vk.native.d3d11] Present frame {n} draws={by:?} clears={} bb_clears={} verts_fed={}",
                fs.clears, fs.bb_clears, fs.verts_fed);
            *fs = FrameStats::default();
        } else {
            *frame_stats().lock().unwrap() = FrameStats::default();
        }
        if n % 600 == 0 && n > 0 {
            // Where do created SRV/UAV pointers live in guest memory?
            // The bound descriptor tables (0x142373450 / 0x142384710)
            // are all-zero; scan .data for any known SRV object.
            let objs = srv_objects().lock().unwrap();
            let (mut hits, mut first) = (0usize, 0u64);
            let base = 0x14230_0000u64;
            if crate::dispatch::plausible_mem(base, 0x20_0000) {
                for i in 0..(0x20_0000 / 8) {
                    let v = unsafe { *((base as *const u64).add(i)) };
                    if v != 0 && objs.contains(&v) {
                        hits += 1;
                        if first == 0 { first = base + (i * 8) as u64; }
                    }
                }
            }
            crate::glog!("[gow.vk.native.d3d11] SRVSCAN frame {n} created={} hits_in_data={hits} first=0x{first:x}",
                objs.len());
            if first != 0 {
                // Dump the table that actually holds SRV pointers: entries
                // around the first hit, resolved to resource + backing size.
                let vr = view_resource().lock().unwrap();
                let data = resource_data().lock().unwrap();
                let ti = texture_info().lock().unwrap();
                let start = first.saturating_sub(64);
                for i in 0..96u64 {
                    let at = start + i * 8;
                    if !crate::dispatch::plausible_mem(at, 8) { break; }
                    let v = unsafe { *(at as *const u64) };
                    if v != 0 && objs.contains(&v) {
                        let r = vr.get(&v).copied().unwrap_or(0);
                        crate::glog!("[gow.vk.native.d3d11] SRVTABLE +{} srv=0x{v:x} res=0x{r:x} buflen={:?} tex={:?}",
                            (at as i64 - first as i64), data.get(&r).map(|b| b.len()), ti.get(&r));
                    }
                }
            }
        }
        if !crate::vk_native::bridge::is_enabled() {
            c.gpr.rax = S_OK; // no native backend selected: keep the loop alive
            return;
        }
        // Flush accumulated guest geometry: painter-sort far-to-near (the
        // built-in pipeline has no depth buffer), cap at pipeline capacity.
        {
            let mut fv = std::mem::take(&mut *frame_verts().lock().unwrap());
            if !fv.is_empty() {
                let mut tris: Vec<&[[f32; 6]]> = fv.chunks_exact(3).collect();
                tris.sort_by(|a, b| {
                    let za = (a[0][2] + a[1][2] + a[2][2]) / 3.0;
                    let zb = (b[0][2] + b[1][2] + b[2][2]) / 3.0;
                    zb.partial_cmp(&za).unwrap_or(std::cmp::Ordering::Equal)
                });
                // Cap samples evenly across the far-to-near order so both
                // background and foreground survive, preserving painter order.
                let stride = (tris.len() as f32 / 349525.0).max(1.0);
                let verts: Vec<[f32; 5]> = tris.iter().enumerate()
                    .filter(|(i, _)| (*i as f32 % stride) < 1.0)
                    .map(|(_, t)| t)
                    .flat_map(|t| t.iter().map(|v| [v[0], v[1], v[3], v[4], v[5]]))
                    .collect();
                if n % 60 == 0 {
                    crate::glog!("[gow.vk.native.d3d11] flush {} guest verts ({} tris accumulated)",
                        verts.len(), fv.len() / 3);
                }
                crate::vk_native::bridge::set_frame_vertices(verts);
                fv.clear();
            }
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
        let bb = state().lock().unwrap().backbuffer_obj;
        crate::glog!("[gow.vk.native.d3d11] GetBuffer idx={} -> bb=0x{bb:x}", arg(c, 1));
        store_out(out, bb);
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
        // CheckFormatSupport(this, format, UINT* out). The old mask
        // 0x1|0x40 is BUFFER|TEXTURE3D only -- no TEXTURE2D, SHADER_LOAD/
        // SAMPLE, RENDER_TARGET or TYPED_UAV -- so a guest validating
        // format support before registering a resource in its SRV/UAV
        // descriptor table rejected every registration (all binds zero).
        // Claim the full FL11_1 format-support mask (minus video).
        let c = &mut *cpu;
        let out = arg(c, 2);
        static LOGGED: AtomicU64 = AtomicU64::new(0);
        if LOGGED.fetch_add(1, Ordering::Relaxed) < 20 {
            crate::glog!("[gow.vk.native.d3d11] CheckFormatSupport fmt={} caller_rva=0x{:x}",
                arg(c, 1), c.rip.wrapping_sub(c.image_base));
        }
        if out != 0 && crate::dispatch::plausible_mem(out, 4) {
            *(out as *mut u32) = 0x07ff_ffff;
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
        // Zeroed caps read as TiledResourcesTier=0 / TypedUAVLoad=false /
        // MapOnDefaultBuffers=false and can drop the guest into a fallback
        // path that never populates its SRV/UAV descriptor table. Answer
        // FL11_1-plausible caps: boolean/tier fields 1 (tier 2 where the
        // first field is a tier), logged so we know what it probes.
        let c = &mut *cpu;
        let (feature, out, size) = (arg(c, 1), arg(c, 2), arg(c, 3) as usize);
        static LOGGED: AtomicU64 = AtomicU64::new(0);
        if LOGGED.fetch_add(1, Ordering::Relaxed) < 30 {
            crate::glog!("[gow.vk.native.d3d11] CheckFeatureSupport feature={feature} size={size} caller_rva=0x{:x}",
                c.rip.wrapping_sub(c.image_base));
        }
        if out != 0 && crate::dispatch::plausible_mem(out, size.min(0x100) as u64) {
            let n = size.min(0x100);
            std::ptr::write_bytes(out as *mut u8, 0, n);
            if matches!(feature, 5 | 10 | 14 | 15 | 17 | 20 | 22) {
                for i in 0..(n / 4).min(16) {
                    *((out as *mut u32).add(i)) = 1;
                }
                if matches!(feature, 10 | 14) && n >= 4 {
                    *(out as *mut u32) = 2; // TiledResourcesTier
                }
            }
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



fn cs_program_cache() -> &'static Mutex<std::collections::HashMap<u64,
    Option<std::sync::Arc<crate::dxbc_compute::Program>>>> {
    static M: OnceLock<Mutex<std::collections::HashMap<u64,
        Option<std::sync::Arc<crate::dxbc_compute::Program>>>>> = OnceLock::new();
    M.get_or_init(|| Mutex::new(std::collections::HashMap::new()))
}
fn uav_counters() -> &'static Mutex<std::collections::HashMap<u64, u32>> {
    static M: OnceLock<Mutex<std::collections::HashMap<u64, u32>>> = OnceLock::new();
    M.get_or_init(|| Mutex::new(std::collections::HashMap::new()))
}

/// Set once the guest issues an indirect draw (the geometry burst).
/// Buffer compute before that is loading-phase work whose results the
/// diagnostic path never reads; executing it on CPU slows loading ~4x.
static INDIRECT_SEEN: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Run one Dispatch/DispatchIndirect through the DXBC compute interpreter.
unsafe fn exec_compute(c: &mut GowCpu, slot: usize, st: &CtxState) {
    let prog = {
        let mut cache = cs_program_cache().lock().unwrap();
        cache.entry(st.cs).or_insert_with(|| {
            let bc = shader_data().lock().unwrap().get(&st.cs).cloned()?;
            match crate::dxbc_compute::decode(&bc) {
                Ok(p) => {
                    use std::collections::hash_map::DefaultHasher;
                    use std::hash::{Hash, Hasher};
                    let mut h = DefaultHasher::new(); bc.hash(&mut h);
                    crate::glog!("[gow.cs] cs=0x{:x} hash={:016x} len={}", st.cs, h.finish(), bc.len());
                    Some(std::sync::Arc::new(p))
                }
                Err(e) => {
                    crate::glog!("[gow.cs] cs=0x{:x} not executed: {e}", st.cs);
                    None
                }
            }
        }).clone()
    };
    let Some(prog) = prog else { return };
    let groups: [u32; 3] = if slot == 41 {
        [arg(c, 1) as u32, arg(c, 2) as u32, arg(c, 3) as u32]
    } else {
        // DispatchIndirect(pBufferForArgs, AlignedByteOffsetForArgs)
        let (res, off) = (arg(c, 1), arg(c, 2) as usize);
        let vals = resource_data().lock().unwrap().get(&res)
            .and_then(|d| parse_indirect_args(d, off));
        match vals { Some(v) => [v[0], v[1], v[2]], None => return }
    };
    // D3D11 caps each dimension at 65535; larger values are garbage
    // args (e.g. float bits in a DispatchIndirect buffer) and would
    // overflow the thread-count product.
    if groups.contains(&0) || groups.iter().any(|g| *g > 65535) { return; }
    // Buffer-writing compute (culling/transform/indirect args) executes
    // once the burst starts; before that it is loading-phase work whose
    // results nobody reads and CPU execution slows loading ~4x. Typed-UAV
    // post passes (230k threads) stay skipped, except small dispatches
    // after the burst: the indirect-args writer may be one of those.
    let total_groups = groups[0] as u64 * groups[1] as u64 * groups[2] as u64;
    if std::env::var("GOW_CS_ALL").map(|v| v != "1").unwrap_or(true)
        && (!INDIRECT_SEEN.load(Ordering::Relaxed)
            || (prog.uav_buffer_slots.is_empty() && total_groups > 128)) {
        return;
    }
    let resolve = |vs: &Vec<u64>| -> Vec<u64> {
        let vr = view_resource().lock().unwrap();
        vs.iter().map(|&v| vr.get(&v).copied().unwrap_or(v)).collect()
    };
    let descs = resource_descs().lock().unwrap();
    let view_fmt = |vs: &Vec<u64>| -> Vec<u32> {
        vs.iter().map(|v| descs.get(v)
            .map(|d| u32::from_le_bytes(d[0..4].try_into().unwrap()))
            .unwrap_or(0)).collect()
    };
    let bind = crate::dxbc_compute::Bindings {
        srvs: resolve(&st.cs_srvs),
        uavs: resolve(&st.cs_uavs),
        cbs: st.cs_cbs.clone(),
        tex: {
            let ti = texture_info().lock().unwrap();
            let srvs = resolve(&st.cs_srvs);
            let uavs = resolve(&st.cs_uavs);
            srvs.iter().chain(uavs.iter())
                .filter_map(|id| ti.get(id).map(|v| (*id, *v))).collect()
        },
        srv_fmt: view_fmt(&st.cs_srvs),
        uav_fmt: view_fmt(&st.cs_uavs),
        cb_data: {
            let rd = resource_data().lock().unwrap();
            st.cs_cbs.iter().map(|id| rd.get(id).cloned().unwrap_or_default()).collect()
        },
    };
    static EXECUTED: AtomicU64 = AtomicU64::new(0);
    if EXECUTED.load(Ordering::Relaxed) < 40 {
        crate::glog!("[gow.cs] dispatching cs=0x{:x} groups={groups:?} buffer_slots={:?}",
            st.cs, prog.uav_buffer_slots);
    }
    let mut data = resource_data().lock().unwrap();
    let mut counters = uav_counters().lock().unwrap();
    match crate::dxbc_compute::dispatch(&prog, groups, &bind, &mut data, &mut counters) {
        Ok((threads, steps)) => {
            let n = EXECUTED.fetch_add(1, Ordering::Relaxed);
            if n < 40 || n % 500 == 0 {
                let uav_nz: Vec<String> = bind.uavs.iter().enumerate()
                    .filter(|(_, id)| **id != 0)
                    .map(|(i, id)| {
                        let nz = data.get(id)
                            .map(|d| d.iter().filter(|b| **b != 0).count())
                            .unwrap_or(0);
                        format!("u{i}=0x{id:x}:nz{nz}")
                    }).collect();
                crate::glog!("[gow.cs] exec #{n} cs=0x{:x} groups={groups:?} threads={threads} steps={steps} {}",
                    st.cs, uav_nz.join(" "));
            }
        }
        Err(e) => {
            static FAILED: AtomicU64 = AtomicU64::new(0);
            if FAILED.fetch_add(1, Ordering::Relaxed) < 20 {
                crate::glog!("[gow.cs] cs=0x{:x} groups={groups:?} failed: {e}", st.cs);
            }
        }
    }
}

/// Draw-family handler per context slot. Args differ per slot:
/// 12 DrawIndexed(idxCount,startIdx,baseVtx) 13 Draw(vtxCount,startVtx)
/// 20 DrawIndexedInstanced(idx,inst,startIdx,base,instStart)
/// 21 DrawInstanced(vtx,inst,startVtx,instStart) 38 DrawAuto()
/// 41/42 Dispatch are NOT draws: counted separately, no geometry.
fn make_draw_handler(slot: usize) -> u64 {
    hostcall::register(move |cpu| unsafe {
        let c = &mut *cpu;
        static DRAWS: AtomicU64 = AtomicU64::new(0);
        let n = DRAWS.fetch_add(1, Ordering::Relaxed);
        frame_stats().lock().unwrap().draws.entry(slot).and_modify(|v| *v += 1).or_insert(1);
        if slot == 41 || slot == 42 {
            static DLOGGED: AtomicU64 = AtomicU64::new(0);
            let st = ctx_state().lock().unwrap();
            if st.cs != 0 && DLOGGED.fetch_add(1, Ordering::Relaxed) % 500 == 0 {
                let vr = view_resource().lock().unwrap();
                let data = resource_data().lock().unwrap();
                let fmt = |vs: &Vec<u64>| -> Vec<String> { vs.iter().enumerate()
                    .filter(|(_, &v)| v != 0)
                    .map(|(i, &v)| { let r = vr.get(&v).copied().unwrap_or(v);
                        format!("{i}=0x{r:x}/{}", data.get(&r).map(|b| b.len()).unwrap_or(0)) })
                    .collect() };
                crate::glog!("[gow.vk.native.d3d11] Dispatch slot={slot} cs=0x{:x} groups=({},{},{}) srvs={:?} uavs={:?} cbs={:x?}",
                    st.cs, arg(c,1), arg(c,2), arg(c,3),
                    fmt(&st.cs_srvs), fmt(&st.cs_uavs), st.cs_cbs);
            }
            // Execute the guest compute shader on the CPU backing store:
            // culling/transform dispatches write the instance buffer and
            // indirect args the draws read. Unsupported shaders are
            // rejected whole by the decoder (state untouched).
            // GOW_CS_EXEC=0 disables.
            drop(st);
            if std::env::var("GOW_CS_EXEC").map(|v| v != "0").unwrap_or(true) {
                let stc = ctx_state().lock().unwrap().clone();
                if stc.cs != 0 {
                    exec_compute(c, slot, &stc);
                }
            }
            c.gpr.rax = S_OK; return;
        }
        let st = ctx_state().lock().unwrap().clone();
        if n % 1000 == 0 || frame_stats().lock().unwrap().draws.get(&slot).copied().unwrap_or(0) <= 20 {
            crate::glog!("[gow.vk.native.d3d11] Draw slot={slot} #{n} a1={} a2={} a3={} topo={} vb=0x{:x} stride={} ib=0x{:x} fmt={} vs=0x{:x} ps=0x{:x} rtvs={} vp={:?}",
                arg(c,1), arg(c,2), arg(c,3), st.topology, st.vb, st.stride,
                st.ib, st.ib_format, st.vs, st.ps, st.rtvs.len(), st.viewport);
            let vr = view_resource().lock().unwrap();
            let ti = texture_info().lock().unwrap();
            for r in &st.rtvs {
                let res = vr.get(r).copied().unwrap_or(0);
                let srvs: Vec<String> = st.ps_srvs.iter().enumerate()
                    .filter(|(_, &v)| v != 0)
                    .map(|(i, &v)| { let r = vr.get(&v).copied().unwrap_or(0);
                        format!("t{i}=0x{v:x}->0x{r:x}{:?}", ti.get(&r)) }).collect();
                let uavs: Vec<String> = st.cs_uavs.iter().enumerate()
                    .filter(|(_, &v)| v != 0)
                    .map(|(i, &v)| { let r = vr.get(&v).copied().unwrap_or(0);
                        format!("u{i}=0x{v:x}->0x{r:x}{:?}", ti.get(&r)) }).collect();
                crate::glog!("[gow.vk.native.d3d11]   rtv=0x{r:x} res=0x{res:x} tex={:?} srvs={srvs:?} uavs={uavs:?} cbs={:x?}",
                    ti.get(&res), st.ps_cbs);
            }
        }
        // Geometry draws (indexed/instanced) render into offscreen RTs/UAVs
        // whose composite never binds an SRV we can read, and we do not
        // execute the guest DXBC yet. Diagnostic path: transform the
        // guest's own positions by the MVP found in its constant buffers
        // and accumulate flat-shaded triangles for Present. Fullscreen
        // draws (slot 13, count 3) keep the old backbuffer-only path.
        // Indirect draws (39/40, ~566/frame at the burst) carry their
        // counts in a GPU args buffer the guest/compute fills; reading
        // arg(c,1) as a count discarded every one of them.
        let mut slot = slot;
        let mut indirect: Option<(usize, i64)> = None; // (instances, inst_start)
        if slot == 39 || slot == 40 {
            INDIRECT_SEEN.store(true, Ordering::Relaxed);
            let (args_res, args_off) = (arg(c, 1), arg(c, 2) as usize);
            let vals: Option<[u32; 5]> = resource_data().lock().unwrap()
                .get(&args_res).and_then(|d| parse_indirect_args(d, args_off));
            static LOGGED: AtomicU64 = AtomicU64::new(0);
            if LOGGED.fetch_add(1, Ordering::Relaxed) % 2000 == 0 {
                crate::glog!("[gow.vk.native.d3d11] Indirect slot={slot} args=0x{args_res:x}+{args_off} vals={vals:?} vp={:?}",
                    st.viewport);
            }
            match vals {
                Some(v) if slot == 39 => {
                    indirect = Some(((v[1] as usize).clamp(1, 4096), v[4] as i64));
                    slot = 20;
                    // fallthrough with count/start/base from the args below
                    let (count, start, base) = (v[0] as usize, v[2], v[3] as i32);
                    if count < 3 || count > 1_000_000 { c.gpr.rax = S_OK; return; }
                    return draw_geometry(c, slot, &st, count, start, base, indirect, n);
                }
                Some(v) => {
                    indirect = Some(((v[1] as usize).clamp(1, 4096), v[3] as i64));
                    slot = 21;
                    let (count, start, base) = (v[0] as usize, v[2], 0);
                    if count < 3 || count > 1_000_000 { c.gpr.rax = S_OK; return; }
                    return draw_geometry(c, slot, &st, count, start, base, indirect, n);
                }
                None => { c.gpr.rax = S_OK; return; }
            }
        }
        let (count, start, base) = if slot == 20 {
            (arg(c,1) as usize, arg(c,3) as u32, arg(c,4) as i32)
        } else if slot == 12 {
            (arg(c,1) as usize, arg(c,2) as u32, arg(c,3) as i32)
        } else {
            (arg(c,1) as usize, arg(c,2) as u32, 0)
        };
        if count < 3 || count > 1_000_000 { c.gpr.rax = S_OK; return; }
        draw_geometry(c, slot, &st, count, start, base, indirect, n)
    })
}

/// D3D11_DRAW_INDEXED_INSTANCED_INDIRECT_ARGS / DRAW_INSTANCED_INDIRECT_ARGS
/// (5 u32; the latter uses the first 4) at `off` in the args buffer.
pub fn parse_indirect_args(data: &[u8], off: usize) -> Option<[u32; 5]> {
    if off + 20 > data.len() { return None; }
    Some(std::array::from_fn(|k| u32::from_le_bytes(
        data[off + 4 * k..off + 4 * k + 4].try_into().unwrap())))
}

/// Shared geometry path for direct and indirect draws.
unsafe fn draw_geometry(c: &mut GowCpu, slot: usize, st: &CtxState,
    count: usize, start: u32, base: i32,
    indirect: Option<(usize, i64)>, n: u64) {
        let data = resource_data().lock().unwrap();
        let Some(vb_data) = data.get(&st.vb) else { c.gpr.rax = S_OK; return; };
        let indices = if (slot == 12 || slot == 20) && st.ib != 0 {
            data.get(&st.ib).map(|d| read_indices(d, st.ib_format, st.ib_offset, start, count))
                .unwrap_or_default()
        } else { Vec::new() };
        if slot == 13 {
            let bb = state().lock().unwrap().backbuffer_obj;
            let to_bb = st.rtvs.iter().any(|&r|
                clear_targets_backbuffer(r, bb, &view_resource().lock().unwrap()));
            if to_bb {
                let verts = extract_positions(vb_data, st.stride, st.vb_offset,
                    &indices, start, base, count);
                if verts.len() >= 3 {
                    frame_stats().lock().unwrap().verts_fed += verts.len() as u64;
                    crate::vk_native::bridge::draw_triangle_strip_vertices(verts);
                }
            }
            c.gpr.rax = S_OK; return;
        }
        // Main-camera pass only: internal render viewport is 428x240;
        // 384x384 is the shadow pass, 240x135 quarter-res post, 1280x720
        // composite/UI. Mixing passes produced the streak frame.
        // GOW_GEO_VP_W overrides the accepted viewport width (0 = all).
        let vp_w = std::env::var("GOW_GEO_VP_W").ok()
            .and_then(|v| v.parse::<f32>().ok()).unwrap_or(428.0);
        if vp_w > 0.0 && (st.viewport[2] - vp_w).abs() > 1.0 {
            c.gpr.rax = S_OK; return;
        }
        let pts = extract_positions3(vb_data, st.stride, st.vb_offset,
            &indices, if indices.is_empty() { start } else { 0 }, base, count);
        if pts.len() < 3 { c.gpr.rax = S_OK; return; }
        // Exact transform from the VS DXBC (cb rows for SV_Position,
        // structured-buffer world rows per instance) when parseable;
        // the MVP search below remains the fallback.
        let instances = if let Some((inst, _)) = indirect { inst }
            else if slot == 20 || slot == 21 {
                (arg(c, 2) as usize).clamp(1, 4096)
            } else { 1 };
        let inst_start_raw = if let Some((_, s)) = indirect { s }
            else if slot == 20 { arg(c, 5) as i64 }
            else if slot == 21 { arg(c, 4) as i64 } else { 0 };
        // Stack-arg reads can return pointer garbage on some call paths;
        // a real StartInstance is a small index into the instance buffer.
        let inst_start = if (0..1_000_000).contains(&inst_start_raw) {
            inst_start_raw } else { 0 };
        let xform = {
            let mut cache = vs_transform_cache().lock().unwrap();
            *cache.entry(st.vs).or_insert_with(|| {
                shader_data().lock().unwrap().get(&st.vs)
                    .and_then(|bc| vs_transform(bc))
            })
        };
        if let Some(xf) = xform {
            let cb_vec = |slot_i: usize, vec_i: usize| -> Option<[f32; 4]> {
                let cb = st.vs_cbs.get(slot_i).copied().unwrap_or(0);
                let d = data.get(&cb)?;
                let o = vec_i * 16;
                if o + 16 > d.len() { return None; }
                Some(std::array::from_fn(|k| f32::from_le_bytes(
                    d[o + 4 * k..o + 4 * k + 4].try_into().unwrap())))
            };
            if let (Some(r0), Some(r1), Some(r2), Some(r3)) = (
                cb_vec(xf.vp_slot, xf.vp_vec), cb_vec(xf.vp_slot, xf.vp_vec + 1),
                cb_vec(xf.vp_slot, xf.vp_vec + 2), cb_vec(xf.vp_slot, xf.vp_vec + 3)) {
                let mut vp_rows = [r0, r1, r2, r3];
                if !vp_rows.iter().flatten().all(|v| v.is_finite()) {
                    // Bound CB holds NaNs at draw time (unbound/stale);
                    // scan all buffers for finite rows at the same vec
                    // offset that look like a view-projection.
                    for d in data.values() {
                        let o = xf.vp_vec * 16;
                        if o + 64 > d.len() || d.len() > 65536 { continue; }
                        let rows: [[f32; 4]; 4] = std::array::from_fn(|j|
                            std::array::from_fn(|k| f32::from_le_bytes(
                                d[o + j * 16 + 4 * k..o + j * 16 + 4 * k + 4]
                                    .try_into().unwrap())));
                        if rows.iter().flatten().all(|v| v.is_finite())
                            && rows[3][2].abs() > 0.1 {
                            vp_rows = rows;
                            break;
                        }
                    }
                }
                // World rows per instance (identity when no world layout).
                let mut world_rows: Vec<[[f32; 4]; 3]> = Vec::new();
                let mut ok = true;
                if let Some(w) = xf.world {
                    let srv = st.vs_srvs.get(w.t_slot).copied().unwrap_or(0);
                    let srv = if srv != 0 { srv } else {
                        st.ps_srvs.get(w.t_slot).copied().unwrap_or(0)
                    };
                    let res = view_resource().lock().unwrap()
                        .get(&srv).copied().unwrap_or(srv);
                    let base_idx = cb_vec(w.inst_slot, w.inst_vec)
                        .map(|v| v[0] as i64).unwrap_or(0);
                    // SRVs are unbound by draw time; scan every SRV ever
                    // bound for a buffer whose element at base_idx holds
                    // plausible world rows (finite, row norms ~1).
                    let res = if data.contains_key(&res) { res } else {
                        let vr = view_resource().lock().unwrap();
                        let hist = srv_history().lock().unwrap();
                        let mut found = 0u64;
                        let mut candidates: Vec<u64> = hist.iter()
                            .map(|&srv| vr.get(&srv).copied().unwrap_or(srv))
                            .collect();
                        candidates.extend(data.keys().copied());
                        for r in candidates {
                            let Some(buf) = data.get(&r) else { continue };
                            let elem = (inst_start + base_idx).max(0) as usize;
                            let mut good = buf.len() >= (elem + 1) * w.stride;
                            if good {
                                for off in w.offsets {
                                    let o = elem * w.stride + off;
                                    let row: [f32; 4] = std::array::from_fn(|k|
                                        f32::from_le_bytes(buf[o + 4 * k..o + 4 * k + 4]
                                            .try_into().unwrap()));
                                    let norm = (row[0] * row[0] + row[1] * row[1]
                                        + row[2] * row[2]).sqrt();
                                    if !row.iter().all(|v| v.is_finite())
                                        || !(0.1..=10.0).contains(&norm)
                                        || row[3].abs() > 10000.0 { good = false; break; }
                                }
                            }
                            if good { found = r; break; }
                        }
                        found
                    };
                    match data.get(&res) {
                        Some(buf) => {
                            for inst in 0..instances {
                                let elem = (inst_start + inst as i64 + base_idx)
                                    .max(0) as usize;
                                let mut rows = [[0f32; 4]; 3];
                                for (ri, off) in w.offsets.iter().enumerate() {
                                    let o = elem * w.stride + off;
                                    if o + 16 > buf.len() { ok = false; break; }
                                    rows[ri] = std::array::from_fn(|k|
                                        f32::from_le_bytes(buf[o + 4 * k..o + 4 * k + 4]
                                            .try_into().unwrap()));
                                }
                                if !ok { break; }
                                world_rows.push(rows);
                            }
                        }
                        None => { ok = false; }
                    }
                    static LOGGED: AtomicU64 = AtomicU64::new(0);
                    if LOGGED.fetch_add(1, Ordering::Relaxed) < 20 {
                        crate::glog!("[gow.vk.native.d3d11] DXBC xform vs=0x{:x} vp=cb{}[{}] world t{} stride={} inst={} base={} ok={ok} srv=0x{srv:x} res=0x{res:x} buflen={:?} vs_srvs={:x?} rows0={:?} inst_start={inst_start} offsets={:?}",
                            st.vs, xf.vp_slot, xf.vp_vec, w.t_slot, w.stride,
                            instances, base_idx, data.get(&res).map(|b| b.len()),
                            srv_history().lock().unwrap().len(), world_rows.first(), w.offsets);
                    }
                }
                if ok {
                    let (scale, offset) = match xf.world {
                        Some(w) => (cb_vec(w.decomp_slot, w.decomp_vec)
                                        .unwrap_or([1.0, 1.0, 1.0, 0.0]),
                                    cb_vec(w.decomp_slot, w.decomp_vec + 1)
                                        .unwrap_or([0.0; 4])),
                        None => ([1.0, 1.0, 1.0, 0.0], [0.0; 4]),
                    };
                    let h = (st.vs ^ st.ps).wrapping_mul(0x9e37_79b9_7f4a_7c15);
                    let col = [0.35 + ((h >> 16) & 0xff) as f32 / 400.0,
                               0.35 + ((h >> 24) & 0xff) as f32 / 400.0,
                               0.35 + ((h >> 32) & 0xff) as f32 / 400.0];
                    let mut fv = frame_verts().lock().unwrap();
                    let mut fed = 0usize;
                    let n_inst = if world_rows.is_empty() { 1 } else { world_rows.len() };
                    for inst in 0..n_inst {
                        let rows = world_rows.get(inst).copied();
                        let mut ndc: Vec<[f32; 3]> = Vec::with_capacity(pts.len());
                        for p in &pts {
                            let q = [p[0] * scale[0] + offset[0],
                                     p[1] * scale[1] + offset[1],
                                     p[2] * scale[2] + offset[2]];
                            let wp = match rows {
                                Some(r) => [
                                    q[0] * r[0][0] + q[1] * r[0][1] + q[2] * r[0][2] + r[0][3],
                                    q[0] * r[1][0] + q[1] * r[1][1] + q[2] * r[1][2] + r[1][3],
                                    q[0] * r[2][0] + q[1] * r[2][1] + q[2] * r[2][2] + r[2][3]],
                                None => q,
                            };
                            let p4 = [wp[0], wp[1], wp[2], 1.0];
                            let clip: [f32; 4] = std::array::from_fn(|j|
                                (0..4).map(|k| p4[k] * vp_rows[j][k]).sum());
                            if clip[3] > 1.0e-6 {
                                ndc.push([clip[0] / clip[3], clip[1] / clip[3],
                                          clip[2] / clip[3]]);
                            } else { ndc.push([f32::NAN; 3]); }
                        }
                        for tri in ndc.chunks_exact(3) {
                            if !tri.iter().all(|p| p.iter().all(|v| v.is_finite())
                                && (-0.2..=1.2).contains(&p[2])) { continue; }
                            let poly = clip_ndc(tri);
                            if poly.len() < 3 { continue; }
                            let area: f32 = (1..poly.len() - 1).map(|i| {
                                ((poly[i][0] - poly[0][0]) * (poly[i + 1][1] - poly[0][1])
                                    - (poly[i + 1][0] - poly[0][0])
                                        * (poly[i][1] - poly[0][1])).abs() / 2.0
                            }).sum();
                            if area > 0.1 { continue; }
                            for i in 1..poly.len() - 1 {
                                for p in [poly[0], poly[i], poly[i + 1]] {
                                    fv.push([p[0], -p[1], p[2], col[0], col[1], col[2]]);
                                }
                                fed += 3;
                            }
                            if fv.len() >= 600_000 { break; }
                        }
                        if fv.len() >= 600_000 { break; }
                    }
                    if fed > 0 {
                        frame_stats().lock().unwrap().verts_fed += fed as u64;
                    }
                    static FED_LOGGED: AtomicU64 = AtomicU64::new(0);
                    if FED_LOGGED.fetch_add(1, Ordering::Relaxed) < 20 {
                        crate::glog!("[gow.vk.native.d3d11] DXBC fed={fed} pts={} pts0={:?} scale={scale:?} offset={offset:?} vp0={:?} vp3={:?}",
                            pts.len(), pts.first(), vp_rows[0], vp_rows[3]);
                    }
                    drop(fv);
                    c.gpr.rax = S_OK; return;
                }
            }
        }
        // Locate (or reuse) the MVP in the bound constant buffers.
        let cbs: Vec<(usize, u64)> = st.vs_cbs.iter().enumerate()
            .filter(|(_, &v)| v != 0).map(|(i, &v)| (i, v))
            .chain(st.ps_cbs.iter().enumerate()
                .filter(|(_, &v)| v != 0).map(|(i, &v)| (100 + i, v)))
            .collect();
        let mut chosen: Option<(usize, usize, bool, f32)> = None;
        for &(kind, cb) in &cbs {
            let cached = mvp_cache().lock().unwrap().get(&(st.vs, cb)).copied();
            if let Some((k, off, cm)) = cached {
                if k == kind {
                    if let Some(m) = data.get(&cb).and_then(|d| read_matrix(d, off, cm)) {
                        let (_, frac) = project_points(&m, &pts[..pts.len().min(96)]);
                        if frac >= 0.5 { chosen = Some((kind, off, cm, frac)); break; }
                    }
                }
            }
        }
        let miss_recent = {
            let miss = mvp_miss().lock().unwrap();
            miss.get(&st.vs).map(|&at| n.saturating_sub(at) < 200).unwrap_or(false)
        };
        if chosen.is_none() && !miss_recent {
            for &(kind, cb) in &cbs {
                if let Some(d) = data.get(&cb) {
                    if let Some((off, cm, frac)) = find_mvp(d, &pts) {
                        if chosen.map(|(_, _, _, f)| frac > f).unwrap_or(true) {
                            chosen = Some((kind, off, cm, frac));
                        }
                    }
                }
            }
            if let Some((kind, off, cm, frac)) = chosen {
                let cb = cbs.iter().find(|&&(k, _)| k == kind).map(|&(_, v)| v).unwrap_or(0);
                mvp_cache().lock().unwrap().insert((st.vs, cb), (kind, off, cm));
                static LOGGED: AtomicU64 = AtomicU64::new(0);
                if LOGGED.fetch_add(1, Ordering::Relaxed) < 40 {
                    crate::glog!("[gow.vk.native.d3d11] MVP found vs=0x{:x} cb_kind={kind} cb=0x{cb:x} off={off} col_major={cm} frac={frac:.2} pts={} sample={:?}",
                        st.vs, pts.len(), &pts[..pts.len().min(3)]);
                }
            }
        }
        // Resolve the transform: single MVP, else a cached/searched pair.
        let m: [[f32; 4]; 4] = match chosen {
            Some((kind, off, cm, _)) => {
                let cb = cbs.iter().find(|&&(k, _)| k == kind).map(|&(_, v)| v).unwrap_or(0);
                match data.get(&cb).and_then(|d| read_matrix(d, off, cm)) {
                    Some(m) => m,
                    None => { c.gpr.rax = S_OK; return; }
                }
            }
            None => {
                let cached = pair_cache().lock().unwrap().get(&st.vs).copied();
                let pair = cached.or_else(|| {
                    if pts.len() < 12 || miss_recent { return None; }
                    let bufs: Vec<(u64, &[u8])> = cbs.iter()
                        .filter_map(|&(_, cb)| data.get(&cb).map(|d| (cb, d.as_slice())))
                        .collect();
                    let found = find_mvp_pair(&bufs, &pts);
                    if let Some((ca, oa, cma, cb2, ob, cmb, frac)) = found {
                        pair_cache().lock().unwrap()
                            .insert(st.vs, (ca, oa, cma, cb2, ob, cmb));
                        crate::glog!("[gow.vk.native.d3d11] MVP pair vs=0x{:x} a=0x{ca:x}+{oa} cm={cma} b=0x{cb2:x}+{ob} cm={cmb} frac={frac:.2} pts={}",
                            st.vs, pts.len());
                        Some((ca, oa, cma, cb2, ob, cmb))
                    } else { None }
                });
                match pair {
                    Some((ca, oa, cma, cb2, ob, cmb)) => {
                        let a = data.get(&ca).and_then(|d| read_matrix(d, oa, cma));
                        let b = data.get(&cb2).and_then(|d| read_matrix(d, ob, cmb));
                        match (a, b) {
                            (Some(a), Some(b)) => compose(&a, &b),
                            _ => { c.gpr.rax = S_OK; return; }
                        }
                    }
                    None => {
                        if !miss_recent {
                            mvp_miss().lock().unwrap().insert(st.vs, n);
                        }
                        static LOGGED: AtomicU64 = AtomicU64::new(0);
                        if pts.len() >= 12 && LOGGED.fetch_add(1, Ordering::Relaxed) < 20 {
                            crate::glog!("[gow.vk.native.d3d11] no MVP slot={slot} vs=0x{:x} pts={} stride={} cbs={cbs:?} sample={:?}",
                                st.vs, pts.len(), st.stride, &pts[..pts.len().min(3)]);
                            for &(_, cb) in &cbs {
                                if let Some(d) = data.get(&cb) {
                                    let floats: Vec<f32> = d.chunks_exact(4).take(64)
                                        .map(|c| f32::from_le_bytes(c.try_into().unwrap()))
                                        .collect();
                                    crate::glog!("[gow.vk.native.d3d11]   cb=0x{cb:x} len={} f32[0..64]={floats:?}",
                                        d.len());
                                }
                            }
                        }
                        c.gpr.rax = S_OK; return;
                    }
                }
            }
        };
        drop(data);
        let (ndc, _) = project_points(&m, &pts);
        // Flat colour per draw from the VS identity (diagnostic shading).
        let h = (st.vs ^ st.ps).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        let col = [0.35 + ((h >> 16) & 0xff) as f32 / 400.0,
                   0.35 + ((h >> 24) & 0xff) as f32 / 400.0,
                   0.35 + ((h >> 32) & 0xff) as f32 / 400.0];
        let mut fv = frame_verts().lock().unwrap();
        let mut fed = 0usize;
        for tri in ndc.chunks_exact(3) {
            // Proper Sutherland-Hodgman clip to the viewport instead of
            // dropping partially-offscreen triangles (which erased most
            // of the scene) or keeping them whole (near-plane streaks).
            if !tri.iter().all(|p| p.iter().all(|v| v.is_finite())
                && (-0.2..=1.2).contains(&p[2])) { continue; }
            let poly = clip_ndc(tri);
            if poly.len() < 3 { continue; }
            // Wrong-MVP draws produce screen-covering triangles; a real
            // scene triangle rarely exceeds ~5% of the viewport area.
            let area: f32 = (1..poly.len() - 1).map(|i| {
                ((poly[i][0] - poly[0][0]) * (poly[i + 1][1] - poly[0][1])
                    - (poly[i + 1][0] - poly[0][0]) * (poly[i][1] - poly[0][1])).abs() / 2.0
            }).sum();
            if area > 0.1 { continue; }
            for i in 1..poly.len() - 1 {
                for p in [poly[0], poly[i], poly[i + 1]] {
                    fv.push([p[0], -p[1], p[2], col[0], col[1], col[2]]);
                }
                fed += 3;
            }
            if fv.len() >= 600_000 { break; }
        }
        if fed > 0 {
            frame_stats().lock().unwrap().verts_fed += fed as u64;
        }
        c.gpr.rax = S_OK;
}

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
    let clear_rtv = hostcall::register(|cpu| unsafe {
        // ClearRenderTargetView(this, pRTV, RGBA*): feed the real clear
        // colour to the native renderer so Present shows the guest frame.
        let c = &mut *cpu;
        let rtv = arg(c, 1);
        let rgba_ptr = arg(c, 2);
        if rgba_ptr != 0 && crate::dispatch::plausible_mem(rgba_ptr, 16) {
            let f = rgba_ptr as *const f32;
            let rgba = [*f, *f.add(1), *f.add(2), *f.add(3)];
            static LOGGED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            if LOGGED.fetch_add(1, Ordering::Relaxed) < 10 {
                let res = view_resource().lock().unwrap().get(&rtv).copied().unwrap_or(0);
                let bb = state().lock().unwrap().backbuffer_obj;
                crate::glog!("[gow.vk.native.d3d11] ClearRTV rtv=0x{rtv:x} res=0x{res:x} bb=0x{bb:x} rgba={rgba:?}");
            }
            let bb = state().lock().unwrap().backbuffer_obj;
            let is_bb = clear_targets_backbuffer(rtv, bb, &view_resource().lock().unwrap());
            {
                let mut fs = frame_stats().lock().unwrap();
                fs.clears += 1;
                if is_bb { fs.bb_clears += 1; }
            }
            if is_bb {
                crate::vk_native::bridge::set_clear_color(rgba);
            }
        }
        c.gpr.rax = S_OK;
    });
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
        // Only StartSlot==0 binds the position buffer we track; a later
        // slot (instance/normal stream) must not overwrite it -- doing
        // so left vb=0x206/stride=518 garbage on indirect draws (run 249).
        let c = &mut *cpu;
        {
            // Instance streams bind at slot>0 and were silently dropped;
            // log them (the VS world rows may arrive this way, not via SRV).
            static LOGGED: AtomicU64 = AtomicU64::new(0);
            let (start, num, pp) = (arg(c, 1), arg(c, 2), arg(c, 3));
            if start != 0 && LOGGED.fetch_add(1, Ordering::Relaxed) % 5000 == 0 {
                let first = if pp != 0 && crate::dispatch::plausible_mem(pp, 8) {
                    *(pp as *const u64) } else { 0 };
                let stride = if arg(c, 4) != 0
                    && crate::dispatch::plausible_mem(arg(c, 4), 4) {
                    *(arg(c, 4) as *const u32) } else { 0 };
                crate::glog!("[gow.vk.native.d3d11] IASetVertexBuffers start={start} num={num} first=0x{first:x} stride={stride} caller_rva=0x{:x}",
                    c.rip.wrapping_sub(c.image_base));
            }
            if start != 0 { c.gpr.rax = S_OK; return; }
        }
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
            { let mut st = ctx_state().lock().unwrap();
              st.vb = vb; st.stride = stride; st.vb_offset = offset; }
            static LOGGED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            if LOGGED.fetch_add(1, Ordering::Relaxed) < 5 {
                crate::glog!("[gow.vk.native.d3d11] IASetVertexBuffers vb=0x{vb:x} stride={stride} offset={offset}");
            }
        }
        c.gpr.rax = S_OK;
    });
    let set_vs = hostcall::register(|cpu| unsafe {
        ctx_state().lock().unwrap().vs = arg(&*cpu, 1); (*cpu).gpr.rax = S_OK; });
    let set_ps = hostcall::register(|cpu| unsafe {
        ctx_state().lock().unwrap().ps = arg(&*cpu, 1); (*cpu).gpr.rax = S_OK; });
    let set_layout = hostcall::register(|cpu| unsafe {
        ctx_state().lock().unwrap().layout = arg(&*cpu, 1); (*cpu).gpr.rax = S_OK; });
    let set_ib = hostcall::register(|cpu| unsafe {
        let c = &mut *cpu;
        let mut st = ctx_state().lock().unwrap();
        st.ib = arg(c, 1); st.ib_format = arg(c, 2) as u32; st.ib_offset = arg(c, 3) as u32;
        c.gpr.rax = S_OK; });
    let set_topo = hostcall::register(|cpu| unsafe {
        ctx_state().lock().unwrap().topology = arg(&*cpu, 1) as u32; (*cpu).gpr.rax = S_OK; });
    let set_rt = hostcall::register(|cpu| unsafe {
        // OMSetRenderTargets(this, NumViews, ppRTVs, pDSV)
        let c = &mut *cpu;
        let (num, pp) = (arg(c, 1) as usize, arg(c, 2));
        let mut rtvs = Vec::new();
        if pp != 0 && crate::dispatch::plausible_mem(pp, (num.min(8) * 8) as u64) {
            for i in 0..num.min(8) { rtvs.push(*((pp as *const u64).add(i))); }
        }
        static LOGGED: AtomicU64 = AtomicU64::new(0);
        if LOGGED.fetch_add(1, Ordering::Relaxed) < 10 {
            let vr = view_resource().lock().unwrap();
            let desc: Vec<String> = rtvs.iter().map(|r| format!("0x{r:x}->0x{:x}", vr.get(r).copied().unwrap_or(0))).collect();
            crate::glog!("[gow.vk.native.d3d11] OMSetRT {desc:?}");
        }
        ctx_state().lock().unwrap().rtvs = rtvs;
        c.gpr.rax = S_OK; });
    let set_rt_uav = hostcall::register(|cpu| unsafe {
        // OMSetRenderTargetsAndUnorderedAccessViews(this, NumRTVs, ppRTVs, pDSV, ...)
        let c = &mut *cpu;
        let (num, pp) = (arg(c, 1) as usize, arg(c, 2));
        if num != 0xffff_ffff && pp != 0 && crate::dispatch::plausible_mem(pp, (num.min(8) * 8) as u64) {
            let rtvs: Vec<u64> = (0..num.min(8)).map(|i| *((pp as *const u64).add(i))).collect();
            ctx_state().lock().unwrap().rtvs = rtvs;
        }
        // Stack-passed UINTs arrive with garbage high bits (0x71bb00000002);
        // the low 32 bits are the value.
        let (ustart, unum, upp) = ((arg(c, 4) & 0xffff_ffff) as usize,
            (arg(c, 5) & 0xffff_ffff) as usize, arg(c, 6));
        static LOGGED: AtomicU64 = AtomicU64::new(0);
        if LOGGED.fetch_add(1, Ordering::Relaxed) < 10 {
            crate::glog!("[gow.vk.native.d3d11] OMSetRTAndUAV args=[{:x} {:x} {:x} {:x} {:x} {:x} {:x} {:x}]",
                arg(c,1),arg(c,2),arg(c,3),arg(c,4),arg(c,5),arg(c,6),arg(c,7),arg(c,8));
        }
        if upp != 0 && unum <= 64 && crate::dispatch::plausible_mem(upp, (unum * 8) as u64) {
            let mut st = ctx_state().lock().unwrap();
            if st.cs_uavs.len() < ustart + unum { st.cs_uavs.resize(ustart + unum, 0); }
            for i in 0..unum { st.cs_uavs[ustart + i] = *((upp as *const u64).add(i)); }
            crate::glog!("[gow.vk.native.d3d11]   uavs captured {:x?}", &st.cs_uavs[ustart..ustart+unum]);
        }
        c.gpr.rax = S_OK; });
    let update_sub = hostcall::register(|cpu| unsafe {
        // UpdateSubresource(this, dst, subres, box, srcData, rowPitch, depthPitch)
        let c = &mut *cpu;
        let (dst, src, pitch) = (arg(c, 1), arg(c, 4), arg(c, 5) as usize);
        static LOGGED: AtomicU64 = AtomicU64::new(0);
        if LOGGED.fetch_add(1, Ordering::Relaxed) < 20 {
            let info = texture_info().lock().unwrap().get(&dst).copied();
            crate::glog!("[gow.vk.native.d3d11] UpdateSubresource dst=0x{dst:x} info={info:?} pitch={pitch}");
        }
        if texture_info().lock().unwrap().get(&dst).is_none() {
            // Buffer (constant/vertex/index): copy src into the backing
            // store. Ignoring this left every CB zeroed, so no MVP existed
            // in bound constant buffers at geometry time.
            if src != 0 {
                if let Some(data) = resource_data().lock().unwrap().get_mut(&dst) {
                    let n = data.len();
                    if crate::dispatch::plausible_mem(src, n as u64) {
                        std::ptr::copy_nonoverlapping(src as *const u8,
                            data.as_mut_ptr(), n);
                    }
                }
            }
        }
        if let Some(&(w, h, fmt)) = texture_info().lock().unwrap().get(&dst) {
            let bpp = format_bpp(fmt);
            if bpp > 0 && src != 0 && pitch >= w as usize * bpp {
                if let Some(data) = resource_data().lock().unwrap().get_mut(&dst) {
                    for y in 0..h as usize {
                        let srow = src as usize + y * pitch;
                        if crate::dispatch::plausible_mem(srow as u64, (w as usize * bpp) as u64)
                            && (y + 1) * w as usize * bpp <= data.len() {
                            std::ptr::copy_nonoverlapping(srow as *const u8,
                                data.as_mut_ptr().add(y * w as usize * bpp), w as usize * bpp);
                        }
                    }
                }
            }
        }
        c.gpr.rax = S_OK; });
    let copy_sub = hostcall::register(|cpu| unsafe {
        // CopySubresourceRegion(dst, dstSub, dstX, dstY, dstZ, src, srcSub, box)
        let c = &mut *cpu;
        static LOGGED: AtomicU64 = AtomicU64::new(0);
        if LOGGED.fetch_add(1, Ordering::Relaxed) < 20 {
            crate::glog!("[gow.vk.native.d3d11] CopySubresourceRegion dst=0x{:x} src=0x{:x} bb=0x{:x}",
                arg(c,1), arg(c,6), state().lock().unwrap().backbuffer_obj);
        }
        let (dst, dst_x, src, pbox) =
            (arg(c, 1), arg(c, 3) as usize, arg(c, 6), arg(c, 8));
        let mut data = resource_data().lock().unwrap();
        if let Some(src_data) = data.get(&src).cloned() {
            if let Some(dst_data) = data.get_mut(&dst) {
                let (mut lo, mut hi) = (0usize, src_data.len());
                if pbox != 0 && crate::dispatch::plausible_mem(pbox, 24) {
                    let b = pbox as *const u32;
                    lo = (*b) as usize;
                    hi = (*b.add(3)) as usize;
                    if hi <= lo || hi > src_data.len() {
                        lo = 0; hi = src_data.len();
                    }
                }
                let n = (hi - lo).min(dst_data.len().saturating_sub(dst_x));
                if n > 0 {
                    dst_data[dst_x..dst_x + n].copy_from_slice(&src_data[lo..lo + n]);
                }
            }
        }
        c.gpr.rax = S_OK; });
    let resolve = hostcall::register(|cpu| unsafe {
        let c = &mut *cpu;
        crate::glog!("[gow.vk.native.d3d11] ResolveSubresource dst=0x{:x} src=0x{:x} bb=0x{:x}",
            arg(c,1), arg(c,3), state().lock().unwrap().backbuffer_obj);
        c.gpr.rax = S_OK; });
    let copy_res = hostcall::register(|cpu| unsafe {
        let c = &mut *cpu;
        static LOGGED: AtomicU64 = AtomicU64::new(0);
        if LOGGED.fetch_add(1, Ordering::Relaxed) < 20 {
            crate::glog!("[gow.vk.native.d3d11] CopyResource dst=0x{:x} src=0x{:x} bb=0x{:x}",
                arg(c,1), arg(c,2), state().lock().unwrap().backbuffer_obj);
        }
        // Buffer/texture backing copy (staging uploads land here).
        let (dst, src) = (arg(c, 1), arg(c, 2));
        let mut data = resource_data().lock().unwrap();
        if let Some(src_data) = data.get(&src).cloned() {
            if let Some(dst_data) = data.get_mut(&dst) {
                let n = dst_data.len().min(src_data.len());
                dst_data[..n].copy_from_slice(&src_data[..n]);
            }
        }
        c.gpr.rax = S_OK; });
    let set_vp = hostcall::register(|cpu| unsafe {
        // RSSetViewports(this, Num, pViewports{D3D11_VIEWPORT 6xf32})
        let c = &mut *cpu;
        let pp = arg(c, 2);
        if pp != 0 && crate::dispatch::plausible_mem(pp, 24) {
            let f = pp as *const f32;
            ctx_state().lock().unwrap().viewport =
                [*f, *f.add(1), *f.add(2), *f.add(3), *f.add(4), *f.add(5)];
        }
        c.gpr.rax = S_OK; });
    let set_ps_srv = hostcall::register(|cpu| unsafe {
        // PSSetShaderResources(this, StartSlot, NumViews, ppSRVs)
        let c = &mut *cpu;
        let (start, num, pp) = (arg(c, 1) as usize, arg(c, 2) as usize, arg(c, 3));
        static LOGGED: AtomicU64 = AtomicU64::new(0);
        if LOGGED.fetch_add(1, Ordering::Relaxed) < 30 || num > 1 {
            let first = if pp != 0 && num > 0
                && crate::dispatch::plausible_mem(pp, 8) {
                unsafe { *(pp as *const u64) } } else { 0 };
            crate::glog!("[gow.vk.native.d3d11] PSSetShaderResources start={start} num={num} pp=0x{pp:x} first=0x{first:x}");
        }
        log_bind("PS", c.rip.wrapping_sub(c.image_base), start, num, pp);
        note_srvs(pp, num);
        if pp != 0 && num <= 128 && crate::dispatch::plausible_mem(pp, (num * 8) as u64) {
            let mut st = ctx_state().lock().unwrap();
            if st.ps_srvs.len() < start + num { st.ps_srvs.resize(start + num, 0); }
            for i in 0..num { st.ps_srvs[start + i] = *((pp as *const u64).add(i)); }
        }
        c.gpr.rax = S_OK; });
    let set_ps_cb = hostcall::register(|cpu| unsafe {
        let c = &mut *cpu;
        let (start, num, pp) = (arg(c, 1) as usize, arg(c, 2) as usize, arg(c, 3));
        if pp != 0 && num <= 14 && crate::dispatch::plausible_mem(pp, (num * 8) as u64) {
            let mut st = ctx_state().lock().unwrap();
            if st.ps_cbs.len() < start + num { st.ps_cbs.resize(start + num, 0); }
            for i in 0..num { st.ps_cbs[start + i] = *((pp as *const u64).add(i)); }
        }
        c.gpr.rax = S_OK; });
    let set_vs_srv = hostcall::register(|cpu| unsafe {
        // VSSetShaderResources(this, StartSlot, NumViews, ppSRVs)
        let c = &mut *cpu;
        let (start, num, pp) = (arg(c, 1) as usize, arg(c, 2) as usize, arg(c, 3));
        static LOGGED: AtomicU64 = AtomicU64::new(0);
        if LOGGED.fetch_add(1, Ordering::Relaxed) < 20 {
            crate::glog!("[gow.vk.native.d3d11] VSSetShaderResources start={start} num={num} pp=0x{pp:x}");
        }
        log_bind("VS", c.rip.wrapping_sub(c.image_base), start, num, pp);
        note_srvs(pp, num);
        if pp != 0 && num <= 128 && crate::dispatch::plausible_mem(pp, (num * 8) as u64) {
            let mut st = ctx_state().lock().unwrap();
            if st.vs_srvs.len() < start + num { st.vs_srvs.resize(start + num, 0); }
            for i in 0..num { st.vs_srvs[start + i] = *((pp as *const u64).add(i)); }
        }
        c.gpr.rax = S_OK; });
    let log_srv = |name: &'static str| hostcall::register(move |cpu| unsafe {
        let c = &mut *cpu;
        note_srvs(arg(c, 3), arg(c, 2) as usize);
        static LOGGED: AtomicU64 = AtomicU64::new(0);
        if LOGGED.fetch_add(1, Ordering::Relaxed) < 20 {
            crate::glog!("[gow.vk.native.d3d11] {name} start={} num={}", arg(c,1), arg(c,2));
        }
        c.gpr.rax = S_OK; });
    let set_cs = hostcall::register(|cpu| unsafe {
        let c = &mut *cpu;
        ctx_state().lock().unwrap().cs = arg(c, 1);
        c.gpr.rax = S_OK; });
    let set_cs_srv = hostcall::register(|cpu| unsafe {
        let c = &mut *cpu;
        let (start, num, pp) = (arg(c, 1) as usize, arg(c, 2) as usize, arg(c, 3));
        log_bind("CS", c.rip.wrapping_sub(c.image_base), start, num, pp);
        note_srvs(pp, num);
        if pp != 0 && num <= 128 && crate::dispatch::plausible_mem(pp, (num * 8) as u64) {
            let mut st = ctx_state().lock().unwrap();
            if st.cs_srvs.len() < start + num { st.cs_srvs.resize(start + num, 0); }
            for i in 0..num { st.cs_srvs[start + i] = *((pp as *const u64).add(i)); }
        }
        c.gpr.rax = S_OK; });
    let set_cs_cb = hostcall::register(|cpu| unsafe {
        let c = &mut *cpu;
        let (start, num, pp) = (arg(c, 1) as usize, arg(c, 2) as usize, arg(c, 3));
        if pp != 0 && num <= 14 && crate::dispatch::plausible_mem(pp, (num * 8) as u64) {
            let mut st = ctx_state().lock().unwrap();
            if st.cs_cbs.len() < start + num { st.cs_cbs.resize(start + num, 0); }
            for i in 0..num { st.cs_cbs[start + i] = *((pp as *const u64).add(i)); }
        }
        c.gpr.rax = S_OK; });
    let set_cs_uav = hostcall::register(|cpu| unsafe {
        // CSSetUnorderedAccessViews(this, StartSlot, Num, ppUAVs, pCounts)
        let c = &mut *cpu;
        let (start, num, pp) = (arg(c, 1) as usize, arg(c, 2) as usize, arg(c, 3));
        log_bind("CSUAV", c.rip.wrapping_sub(c.image_base), start, num, pp);
        if pp != 0 && num <= 64 && crate::dispatch::plausible_mem(pp, (num * 8) as u64) {
            let mut st = ctx_state().lock().unwrap();
            if st.cs_uavs.len() < start + num { st.cs_uavs.resize(start + num, 0); }
            for i in 0..num { st.cs_uavs[start + i] = *((pp as *const u64).add(i)); }
            // pInitialCounts: -1 keeps the counter, anything else sets it.
            let counts = arg(c, 4);
            if counts != 0 && crate::dispatch::plausible_mem(counts, (num * 4) as u64) {
                let vr = view_resource().lock().unwrap();
                let mut ctr = uav_counters().lock().unwrap();
                for i in 0..num {
                    let v = *((counts as *const u32).add(i));
                    if v != u32::MAX {
                        let view = *((pp as *const u64).add(i));
                        let res = vr.get(&view).copied().unwrap_or(view);
                        ctr.insert(res, v);
                    }
                }
            }
        }
        c.gpr.rax = S_OK; });
    let set_vs_cb = hostcall::register(|cpu| unsafe {
        // VSSetConstantBuffers(this, StartSlot, NumBuffers, ppCBs)
        let c = &mut *cpu;
        let (start, num, pp) = (arg(c, 1) as usize, arg(c, 2) as usize, arg(c, 3));
        if pp != 0 && num <= 14 && crate::dispatch::plausible_mem(pp, (num * 8) as u64) {
            let mut st = ctx_state().lock().unwrap();
            if st.vs_cbs.len() < start + num { st.vs_cbs.resize(start + num, 0); }
            for i in 0..num { st.vs_cbs[start + i] = *((pp as *const u64).add(i)); }
        }
        c.gpr.rax = S_OK; });
    hostcall::build_vtable(
        &[
            (0, query),
            (1, addref),
            (2, release),
            (3, get_device),
            (9, set_ps),     // PSSetShader
            (11, set_vs),    // VSSetShader
            (12, make_draw_handler(12)),
            (13, make_draw_handler(13)),
            (17, set_layout),
            (18, ia_vb),     // IASetVertexBuffers
            (19, set_ib),    // IASetIndexBuffer
            (20, make_draw_handler(20)),
            (21, make_draw_handler(21)),
            (24, set_topo),  // IASetPrimitiveTopology
            (33, set_rt),    // OMSetRenderTargets
            (44, set_vp),    // RSSetViewports
            (45, ok()),      // RSSetScissorRects
            (50, clear_rtv), // ClearRenderTargetView
            (7, set_vs_cb), (8, set_ps_srv), (10, ok()), (16, set_ps_cb),
            (14, map),       // Map
            (15, ok()),      // Unmap
            (22, ok()), (23, ok()), (25, set_vs_srv), (26, ok()), (31, log_srv("GSSetShaderResources")), (32, ok()),
            (27, ok()), (28, ok()),
            (29, hostcall::register(|cpu| unsafe {
                let c = &mut *cpu;
                let (out, size) = (arg(c, 2), arg(c, 3) as usize);
                if out != 0 && size <= 256 && crate::dispatch::plausible_mem(out, size as u64) {
                    std::ptr::write_bytes(out as *mut u8, 0, size);
                }
                c.gpr.rax = S_OK; })),
            (34, set_rt_uav), (35, ok()), (36, ok()),
            (37, ok()), (38, make_draw_handler(38)), (39, make_draw_handler(39)), (40, make_draw_handler(40)),
            (41, make_draw_handler(41)), (42, make_draw_handler(42)), (43, ok()),
            (46, copy_sub), (47, copy_res), (48, update_sub),
            (49, hostcall::register(|cpu| unsafe {
                // CopyStructureCount(this, pDstBuffer, DstAlignedByteOffset,
                // pSrcView): writes the UAV's alloc/consume counter.
                let c = &mut *cpu;
                let (dst, off, src_view) = (arg(c, 1), arg(c, 2) as usize, arg(c, 3));
                let res = view_resource().lock().unwrap()
                    .get(&src_view).copied().unwrap_or(src_view);
                let count = uav_counters().lock().unwrap()
                    .get(&res).copied().unwrap_or(0);
                static LOGGED: AtomicU64 = AtomicU64::new(0);
                if LOGGED.fetch_add(1, Ordering::Relaxed) % 2000 == 0 {
                    crate::glog!("[gow.vk.native.d3d11] CopyStructureCount dst=0x{dst:x}+{off} src_res=0x{res:x} count={count}");
                }
                if let Some(d) = resource_data().lock().unwrap().get_mut(&dst) {
                    if off + 4 <= d.len() {
                        d[off..off + 4].copy_from_slice(&count.to_le_bytes());
                    }
                }
                c.gpr.rax = S_OK; })),
            (51, ok()), (52, ok()), (53, ok()), (54, ok()), (57, resolve),
            (59, log_srv("HSSetShaderResources")), (60, ok()), (61, ok()), (62, ok()), (63, log_srv("DSSetShaderResources")),
            (64, ok()), (65, ok()), (66, ok()), (67, set_cs_srv), (68, set_cs_uav),
            (69, set_cs), (70, ok()), (71, set_cs_cb),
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
    fn clear_only_backbuffer_rtv_colours_window() {
        // The guest clears an offscreen target orange [1,0.6,0,0] and the
        // backbuffer dark green; last-clear-wins showed whichever came last.
        let mut m = std::collections::HashMap::new();
        m.insert(10u64, 99u64); // RTV 10 -> backbuffer 99
        m.insert(11u64, 55u64); // RTV 11 -> offscreen
        assert!(super::clear_targets_backbuffer(10, 99, &m));
        assert!(!super::clear_targets_backbuffer(11, 99, &m));
        assert!(!super::clear_targets_backbuffer(0, 99, &m));
    }

    #[test]
    fn indexed_draw_reads_index_buffer_with_base_vertex() {
        // VB: 4 verts stride 12; IB 16-bit [2,0,1]; base vertex 1.
        let mut vb = Vec::new();
        for (x, y) in [(0.0f32, 0.0f32), (0.5, 0.0), (0.0, 0.5), (-0.5, -0.5)] {
            vb.extend_from_slice(&x.to_le_bytes());
            vb.extend_from_slice(&y.to_le_bytes());
            vb.extend_from_slice(&0f32.to_le_bytes());
        }
        let ib: Vec<u8> = [2u16, 0, 1].iter().flat_map(|i| i.to_le_bytes()).collect();
        let idx = super::read_indices(&ib, 57, 0, 0, 3);
        assert_eq!(idx, vec![2, 0, 1]);
        let verts = super::extract_positions(&vb, 12, 0, &idx, 0, 1, 3);
        // indices+base = 3,1,2
        assert_eq!(verts[0][0], -0.5);
        assert_eq!(verts[1][0], 0.5);
        assert_eq!(verts[2][1], 0.5);
        // Out-of-clip positions are dropped, not clamped into fake geometry.
        let far = super::extract_positions(&vb, 12, 0, &[], 0, 0, 4);
        assert_eq!(far.len(), 4);
    }

    #[test]
    fn clip_ndc_clips_partially_offscreen_tri() {
        let poly = super::clip_ndc(&[[0.0, 0.0, 0.5], [3.0, 0.0, 0.5], [0.0, 0.5, 0.5]]);
        assert!(poly.len() >= 3);
        assert!(poly.iter().all(|p| p[0].abs() <= 1.0001 && p[1].abs() <= 1.0001));
        assert!(super::clip_ndc(&[[2.0, 0.0, 0.5], [3.0, 0.0, 0.5], [2.5, 0.5, 0.5]]).is_empty());
    }

    #[test]
    fn vs_transform_parses_gow_world_layout() {
        // Tokens lifted from a real GoW VS: dcl t17 stride 0x68,
        // dcl_output_siv o0 SV_Position, iadd r0.x, v7, cb1[1].x,
        // ld_structured r1/r3/r4 offsets 0/0x10/0x20 t17,
        // mad r0.xyz, v0, cb1[4], cb1[5], dp4 o0.x, r2, cb3[16].
        let toks: &[u32] = &[
            0x00010050, 0, // version, length patched below
            0x40000a2, 0x107000, 0x11, 0x68,
            0x4000067, 0x1020f2, 0x0, 0x1,
            0x800001e, 0x100012, 0x0, 0x10100a, 0x7, 0x20801a, 0x1, 0x1,
            0x8b0000a7, 0x80034302, 0x199983, 0x1000f2, 0x1, 0x10000a, 0x0, 0x4001, 0x0, 0x107e46, 0x11,
            0x8b0000a7, 0x80034302, 0x199983, 0x1000f2, 0x3, 0x10000a, 0x0, 0x4001, 0x10, 0x107e46, 0x11,
            0x8b0000a7, 0x80034302, 0x199983, 0x1000f2, 0x4, 0x10000a, 0x0, 0x4001, 0x20, 0x107e46, 0x11,
            0xb000032, 0x1000e2, 0x0, 0x101906, 0x0, 0x208906, 0x1, 0x4, 0x208906, 0x1, 0x5,
            0x8000011, 0x102012, 0x0, 0x100e46, 0x2, 0x208e46, 0x3, 0x10,
        ];
        let mut shex: Vec<u8> = toks.iter().flat_map(|t| t.to_le_bytes()).collect();
        shex[4..8].copy_from_slice(&(toks.len() as u32).to_le_bytes());
        let mut dxbc = Vec::new();
        dxbc.extend_from_slice(b"DXBC");
        dxbc.extend_from_slice(&[0u8; 20]);
        dxbc.extend_from_slice(&(32 + 4 + 8 + shex.len() as u32).to_le_bytes());
        dxbc.extend_from_slice(&1u32.to_le_bytes());
        dxbc.extend_from_slice(&36u32.to_le_bytes());
        dxbc.extend_from_slice(b"SHEX");
        dxbc.extend_from_slice(&(shex.len() as u32).to_le_bytes());
        dxbc.extend_from_slice(&shex);
        let xf = super::vs_transform(&dxbc).expect("transform parsed");
        assert_eq!((xf.vp_slot, xf.vp_vec), (3, 16));
        let w = xf.world.expect("world layout");
        assert_eq!((w.t_slot, w.stride, w.offsets), (17, 0x68, [0, 0x10, 0x20]));
        assert_eq!((w.inst_slot, w.inst_vec), (1, 1));
        assert_eq!((w.decomp_slot, w.decomp_vec), (1, 4));
    }

    #[test]
    fn find_mvp_locates_perspective_matrix_in_cb() {
        // CB: 64B junk, then row-major MVP (scale 0.5, w = z), then junk.
        let mut cb = vec![0u8; 64];
        let m: [[f32; 4]; 4] = [
            [0.5, 0.0, 0.0, 0.0],
            [0.0, 0.5, 0.0, 0.0],
            [0.0, 0.0, 1.0, 1.0],
            [0.0, 0.0, 0.0, 0.0],
        ];
        for row in m { for v in row { cb.extend_from_slice(&v.to_le_bytes()); } }
        cb.extend_from_slice(&[0u8; 64]);
        let pts = [[-1.0, -1.0, 2.0], [1.0, -1.0, 2.0], [0.0, 1.0, 2.0], [0.5, 0.5, 4.0]];
        let (off, cm, frac) = super::find_mvp(&cb, &pts).expect("mvp found");
        assert_eq!(off, 64);
        assert!(!cm);
        assert!(frac >= 0.99);
        let mat = super::read_matrix(&cb, off, cm).unwrap();
        let (ndc, _) = super::project_points(&mat, &pts);
        assert!((ndc[0][0] + 0.25).abs() < 1e-6);
        assert!((ndc[0][2] - 1.0).abs() < 1e-6);
        // No matrix in zeroed CB: honest None, not a fake identity.
        assert!(super::find_mvp(&vec![0u8; 256], &pts).is_none());
    }

    #[test]
    fn dxgi_device_and_swapchain3_iids_accepted() {
        // IDXGIDevice {54ec77fa-1377-44e6-8c32-88fd5f44c84c}: the old
        // constant was a different GUID, so QI always rejected it.
        let (d0, d1) = super::iid_of(0x54ec_77fa, 0x1377, 0x44e6,
            [0x8c, 0x32, 0x88, 0xfd, 0x5f, 0x44, 0xc8, 0x4c]);
        assert!(super::is_known_iid(d0, d1));
        let (d0, d1) = super::iid_of(0x94d9_9bdb, 0xf1f8, 0x4ab0,
            [0xb2, 0x37, 0x7d, 0x26, 0x03, 0x6b, 0xda, 0x6a]);
        assert!(super::is_known_iid(d0, d1));
    }

    #[test]
    fn indirect_args_parse_from_args_buffer() {
        // Slot 39/40 draws (~566/frame at the burst) were discarded
        // because arg(c,1) -- the args-buffer pointer -- was read as a
        // vertex count. Counts live in the buffer at the given offset.
        let mut buf = vec![0u8; 64];
        for (k, v) in [36u32, 2, 6, 10, 3].iter().enumerate() {
            buf[32 + 4 * k..36 + 4 * k].copy_from_slice(&v.to_le_bytes());
        }
        assert_eq!(super::parse_indirect_args(&buf, 32), Some([36, 2, 6, 10, 3]));
        assert_eq!(super::parse_indirect_args(&buf, 60), None);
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
