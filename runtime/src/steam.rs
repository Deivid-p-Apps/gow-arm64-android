//! Steamworks (steam_api64) minimal stub, plus the Sony compatibility DLLs the
//! PC build imports (libSceGnm/Pad/JobManager/GpuAddress). Only what the IAT
//! resolves is stubbed; unknown entry points are counted, never faked.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;

/// A fake Steam interface object: the game dereferences the return of
/// `SteamInternal_ContextInit` as `iface->vtable->method(...)` (observed at
/// RVA 0x538756: `mov rcx,[rax]; mov rax,[rcx]; call [rax+0x10]`). Returning
/// `1` made those loads hit address 0x1/0x0/0x10 and the call a MISSCALL.
/// Return a real object whose vtable slots are host thunks returning 0, so
/// interface calls land somewhere defined and counted, never wild.
fn fake_interface() -> u64 {
    static OBJ: OnceLock<u64> = OnceLock::new();
    *OBJ.get_or_init(|| {
        // Guest pattern: rcx=[rax]; rax=[rcx]; call [rax+0x10] — i.e.
        // return -> ptr to interface -> vtable. Two levels of indirection.
        // Slot 4 is ISteamApps::GetCurrentGameLanguage in the boot path
        // (RVA 0x4252bb): the game strcmp's the return against its language
        // table. The generic COM notimpl thunk returned E_NOTIMPL
        // (0x80004001) and the game dereferenced it as char*. Return a
        // real guest-readable "english" string; other slots return 0
        // (Steam methods return values/pointers, not HRESULTs).
        let zero = crate::hostcall::register(|cpu| unsafe {
            (*cpu).gpr.rax = 0;
        });
        let lang = crate::hostcall::register(|cpu| unsafe {
            static LANG: &[u8] = b"english\0";
            (*cpu).gpr.rax = LANG.as_ptr() as u64;
        });
        let mut vt = vec![zero; 64];
        vt[4] = lang;
        let boxed = vt.into_boxed_slice();
        let vtable = boxed.as_ptr() as u64;
        std::mem::forget(boxed);
        let obj = Box::new([vtable; 8]);
        let obj_ptr = obj.as_ptr() as u64;
        std::mem::forget(obj);
        let holder = Box::new([obj_ptr; 4]);
        let ptr = holder.as_ptr() as u64;
        std::mem::forget(holder);
        ptr
    })
}

pub fn steam_api64(func: &str) -> Option<u64> {
    static INITED: AtomicBool = AtomicBool::new(false);
    match func {
        "SteamAPI_Init" | "SteamAPI_InitSafe" | "SteamInternal_Init" => {
            INITED.store(true, Ordering::Relaxed);
            Some(1) // appid != 0 => success
        }
        "SteamAPI_RestartAppIfNecessary" => Some(0),
        "SteamAPI_Shutdown" => Some(0),
        "SteamAPI_IsSteamRunning" => Some(1),
        "SteamAPI_GetHSteamUser" | "SteamAPI_GetHSteamPipe" => Some(1),
        "SteamAPI_RegisterCallback" | "SteamAPI_UnregisterCallback" => Some(0),
        "SteamAPI_RunCallbacks" => Some(0),
        "SteamInternal_ContextInit" => Some(fake_interface()),
        "SteamInternal_FindOrCreateUserInterface" | "SteamInternal_CreateInterface" => {
            Some(fake_interface())
        }
        "SteamAPI_GetSteamInstallPath" => Some(0),
        "SteamAPI_UseBreakpadCrashHandler" => Some(0),
        _ => None,
    }
}

/// Sony compatibility layer (libSceGnm/GpuAddress/Pad): this PC build
/// routes texture sizing through these DLLs. The old generic stub returned
/// 0 and wrote nothing: Texture::getSizeAlign's hidden out-param stayed
/// stack garbage, the game read {size=0x28/0x1, align=0}, and the top-down
/// allocator with align=0 inserted a near-zero descriptor into the Root
/// pool free-list — every later alloc returned a low offset and the boot
/// degraded into the shuffle loop. Implement the texture core for real:
/// TextureSpec (0x30), Texture regs (0x20), SizeAlign {u32 size, u32
/// align} via hidden out in RDX (this in RCX), rax = hidden out.
pub unsafe fn sce_call(cpu: *mut crate::dispatch::GowCpu, dll: &str, func: &str) -> u64 {
    use crate::dispatch::plausible_mem;
    let c = &mut *cpu;
    let (a0, a1, a2, a3) = (c.gpr.rcx, c.gpr.rdx, c.gpr.r8, c.gpr.r9);
    let stack = |n: u64| -> u64 {
        let a = c.gpr.rsp + 0x28 + n * 8;
        if plausible_mem(a, 8) { *(a as *const u64) } else { 0 }
    };
    let rd32 = |a: u64| -> u32 {
        if plausible_mem(a, 4) { *(a as *const u32) } else { 0 }
    };
    let wr32 = |a: u64, v: u32| {
        if plausible_mem(a, 4) { *(a as *mut u32) = v; }
    };
    // Encode a Texture (8 u32 regs) from spec fields.
    let encode = |tex: u64, ty: u32, w: u32, h: u32, depth: u32, mips: u32, slices: u32, df: u32, tile: u32| {
        let (w, h, depth, mips, slices) = (w.max(1), h.max(1), depth.max(1), mips.max(1), slices.max(1));
        wr32(tex, 0);
        wr32(tex + 4, 0);
        wr32(tex + 8, (w - 1) | ((h - 1) << 14));
        wr32(tex + 12, (ty << 28) | (tile << 20));
        wr32(tex + 16, depth - 1);
        wr32(tex + 20, ((slices - 1) << 13) | ((mips - 1) << 4));
        wr32(tex + 24, df);
        wr32(tex + 28, 0);
    };
    let decode = |tex: u64| -> (u32, u32, u32, u32, u32, u32, u32, u32) {
        let r2 = rd32(tex + 8);
        let r3 = rd32(tex + 12);
        let r5 = rd32(tex + 20);
        (
            r3 >> 28,                 // type
            (r2 & 0x3fff) + 1,        // width
            ((r2 >> 14) & 0x3fff) + 1, // height
            (rd32(tex + 16) & 0x1fff) + 1, // depth
            ((r5 >> 4) & 0xf) + 1,    // mips
            ((r5 >> 13) & 0x1fff) + 1, // slices
            rd32(tex + 24),           // data format (private reg6)
            (r3 >> 20) & 0x1f,        // tile mode
        )
    };
    let ret = match func {
        // TextureSpec::init(this) -> void
        f if f.contains("init@TextureSpec") => {
            for i in 0..12u64 { wr32(a0 + i * 4, 0); }
            wr32(a0 + 0x0c, 1); // depth
            wr32(a0 + 0x14, 1); // mips
            wr32(a0 + 0x18, 1); // slices
            0
        }
        // Texture::init(this, spec*) -> i32
        f if f.contains("init@Texture@") => {
            let (ty, w, h, depth, mips, slices, df, tile) = (
                rd32(a1), rd32(a1 + 4), rd32(a1 + 8), rd32(a1 + 0x0c),
                rd32(a1 + 0x14), rd32(a1 + 0x18), rd32(a1 + 0x1c), rd32(a1 + 0x20),
            );
            encode(a0, ty, w, h, depth, mips, slices, df, tile);
            static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            if N.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 16 {
                crate::glog!("[gow.sce] Texture::init type{ty} {w}x{h} depth{depth} mips{mips} slices{slices} fmt0x{df:x} tile{tile}");
            }
            0
        }
        // Texture::getSizeAlign(this, hidden_out) -> rax = hidden_out
        f if f.contains("getSizeAlign@Texture") => {
            let (ty, w, h, depth, mips, slices, df, _tile) = decode(a0);
            let (size, align) = texture_size_align(ty, w, h, depth, mips, slices, df);
            wr32(a1, size);
            wr32(a1 + 4, align);
            a1
        }
        // Texture::getDataFormat(this, hidden_out) -> rax = hidden_out
        f if f.contains("getDataFormat@Texture") => {
            wr32(a1, rd32(a0 + 24));
            a1
        }
        f if f.contains("getLastMipLevel") => ((rd32(a0 + 20) >> 4) & 0xf) as u64,
        // initAs2d/2dArray/3d/Cubemap(this, hidden_out, w, h, ..., mips,
        // format, tile, ...): encode + write SizeAlign to hidden out.
        f if f.contains("initAs") => {
            let (ty, slices, depth) = if f.contains("Cubemap") {
                (11, 6, 1)
            } else if f.contains("3d") {
                (10, 1, a3 as u32)
            } else if f.contains("2dArray") {
                (13, a3 as u32, 1)
            } else {
                (9, 1, 1)
            };
            // (w=a2, h=a3 for 2d/cubemap; array/3d shift by one)
            let (w, h, mips, df, tile) = if ty == 9 || ty == 11 {
                (a2 as u32, a3 as u32, stack(0) as u32, stack(1) as u32, stack(2) as u32)
            } else {
                (a2 as u32, a3 as u32, stack(1) as u32, stack(2) as u32, stack(3) as u32)
            };
            let (w, h) = if ty == 13 || ty == 10 { (a2 as u32, stack(0) as u32) } else { (w, h) };
            encode(a0, ty, w, h, depth, mips, slices, df, tile);
            let (size, align) = texture_size_align(ty, w, h, depth, mips, slices, df);
            wr32(a1, size);
            wr32(a1 + 4, align);
            a1
        }
        // DataFormat::build(surf, chanType, x, y, z, w) -> u32
        f if f.contains("build@DataFormat") => {
            let (x, y, z, w) = (a2 as u32, a3 as u32, stack(0) as u32, stack(1) as u32);
            ((a0 as u32) | ((a1 as u32) << 8) | (x << 12) | (y << 15) | (z << 18) | (w << 21)) as u64
        }
        f if f.contains("getSurfaceFormat@DataFormat") => (a0 & 0xff) as u64,
        f if f.contains("getTextureChannelType@DataFormat") || f.contains("getChannelType@DataFormat") => {
            ((a0 >> 8) & 0xf) as u64
        }
        f if f.contains("getBitsPerElement@DataFormat") => {
            (bytes_per_pixel(a0 as u32) * 8) as u64
        }
        // DataFormat::getChannel(this=df by value, index) -> TextureChannel
        // field x/y/z/w at bits 12/15/18/21 (see build@DataFormat above).
        // The generic 0 stub answered channel 0 for every component 4818x.
        f if f.contains("getChannel@DataFormat") => {
            let shift = 12 + 3 * (a1 as u32).min(3);
            (((a0 as u32) >> shift) & 7) as u64
        }
        // GpuAddress::computeTextureSurfaceOffsetAndSize(offset*, size*,
        // tex*, mip, slice) -> i32. Out-params were never written (5219x):
        // guest read stack garbage as texture offset/size.
        f if f.contains("computeTextureSurfaceOffsetAndSize") => {
            let (ty, w, h, depth, mips, slices, df, _tile) = decode(a2);
            let mip = (a3 as u32).min(mips.saturating_sub(1));
            let (offset, size) = mip_offset_size(ty, w, h, depth, slices, df, mip);
            if plausible_mem(a0, 8) { *(a0 as *mut u64) = offset; }
            if plausible_mem(a1, 8) { *(a1 as *mut u64) = size; }
            0
        }
        // GpuAddress out-params: must be written, they were stack garbage.
        f if f.contains("getFlagsForSurfaceType") => { wr32(a1, 0); 0 }
        f if f.contains("getMicroTileModeForSurfaceType") => { wr32(a1, 0); 0 }
        f if f.contains("getArrayModeForSurfaceType") => { wr32(a1, 1); 0 } // linear
        f if f.contains("computeSurfaceTileMode") => { wr32(a1, 8); 0 } // game's linear tile
        // scePad: Open returns a handle; Read zeroes ScePadData (buttons,
        // sticks, triggers, touch, timestamp ~ 96 bytes) so the guest sees a
        // connected pad at rest instead of untouched stack garbage.
        // GOW_PAD_BUTTONS=<hex> injects that button mask after 600 reads
        // (press-any-button screens) for headless runs.
        f if f.contains("scePadOpen") => 1,
        f if f.contains("scePadRead") => {
            static READS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let n = READS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if plausible_mem(a1, 96) {
                std::ptr::write_bytes(a1 as *mut u8, 0, 96);
                // analog sticks centred (128), connected flag at +0x54-ish
                *((a1 + 8) as *mut u8) = 128;
                *((a1 + 9) as *mut u8) = 128;
                *((a1 + 10) as *mut u8) = 128;
                *((a1 + 11) as *mut u8) = 128;
                if n > 600 {
                    if let Ok(v) = std::env::var("GOW_PAD_BUTTONS") {
                        let mask = u32::from_str_radix(v.trim_start_matches("0x"), 16).unwrap_or(0);
                        *(a1 as *mut u32) = mask;
                    }
                }
            }
            0
        }
        _ => {
            crate::glog!("[gow.sce] {dll}!{func} -> 0");
            0
        }
    };
    ret
}

/// Bytes per pixel for a Gnm DataFormat (surface_format in bits 0..8).
fn bytes_per_pixel(df: u32) -> u32 {
    if df == 0x00b2_4705 {
        return 8;
    }
    match df & 0xff {
        1 => 1,
        2 | 3 | 35 | 38 => 2,
        4 | 5 | 6 | 9 | 10 | 37 | 39 | 40 | 41 => 4,
        11 | 12 => 8,
        14 => 16,
        36 => 1,
        _ => 4,
    }
}

/// Offset of mip `mip` within the linear layout and that mip's size
/// (all slices/faces), consistent with texture_size_align's summation.
fn mip_offset_size(ty: u32, w: u32, h: u32, depth: u32, slices: u32, df: u32, mip: u32) -> (u64, u64) {
    let level = |i: u32| -> u64 {
        let (size, _) = texture_size_align(ty, (w >> i).max(1), (h >> i).max(1),
            (depth >> i).max(1), 1, slices, df);
        size as u64
    };
    let offset: u64 = (0..mip).map(level).sum();
    (offset, level(mip))
}

/// Linear texture size/align: sum mips, multiply slices (cubemap = 6
/// faces), BC formats round w/h up to 4 per mip. Align 256, min size 256.
fn texture_size_align(ty: u32, w: u32, h: u32, depth: u32, mips: u32, slices: u32, df: u32) -> (u32, u32) {
    let bpp = bytes_per_pixel(df) as u64;
    let bc = (35..=41).contains(&(df & 0xff));
    let faces = if ty == 11 { 6 } else { slices.max(1) } as u64;
    let mut total: u64 = 0;
    for i in 0..mips.max(1).min(16) {
        let mut mw = (w >> i).max(1) as u64;
        let mut mh = (h >> i).max(1) as u64;
        if bc {
            mw = mw.div_ceil(4);
            mh = mh.div_ceil(4);
            total += mw * mh * bpp * (depth >> i).max(1) as u64;
        } else {
            total += mw * mh * bpp * (depth >> i).max(1) as u64;
        }
    }
    total *= faces;
    let size = total.div_ceil(256) * 256;
    (size.max(256).min(u32::MAX as u64) as u32, 256)
}

/// XInput 1.4: report a neutral (disconnected-style) state until the Android
/// input layer maps real gamepads. Returning 0 = no controller is a real state,
/// not a fake success.
pub fn xinput(func: &str) -> Option<u64> {
    match func {
        "ord#2" => Some(0), // XInputGetState -> ERROR_DEVICE_NOT_CONNECTED
        "ord#3" => Some(0), // XInputSetState
        _ => Some(0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn texture_size_align_examples() {
        // Default 4x4 / 4x1 RGBA8 (df 0xfac00a): min size, align 256.
        assert_eq!(texture_size_align(9, 4, 4, 1, 1, 1, 0x00fa_c00a), (256, 256));
        assert_eq!(texture_size_align(9, 4, 1, 1, 1, 1, 0x00fa_c00a), (256, 256));
        // 1920x1080 R8 (surface 1), 10 slices.
        assert_eq!(texture_size_align(13, 1920, 1080, 1, 1, 10, 1), (20_736_000, 256));
    }

    #[test]
    fn mip_offset_size_matches_total() {
        // 64x64 RGBA8, 3 mips: levels 16384 + 4096 + 1024 (256-aligned).
        let (off, size) = mip_offset_size(9, 64, 64, 1, 1, 0x00fa_c00a, 1);
        assert_eq!((off, size), (16384, 4096));
        let (off0, size0) = mip_offset_size(9, 64, 64, 1, 1, 0x00fa_c00a, 0);
        assert_eq!((off0, size0), (0, 16384));
    }

    #[test]
    fn context_init_returns_dereferenceable_interface() {
        // Regression: returning 1 made the guest load [1], [0], [0x10] and
        // MISSCALL at RVA 0x538761. The return must be an object whose first
        // qword is a vtable of host thunks.
        let obj = steam_api64("SteamInternal_ContextInit").unwrap();
        assert!(obj > 0x10000, "obj={obj:#x}");
        let iface = unsafe { *(obj as *const u64) };
        let vtable = unsafe { *(iface as *const u64) };
        let slot2 = unsafe { *((vtable + 0x10) as *const u64) };
        assert!(crate::hostcall::is_thunk(slot2), "slot2={slot2:#x}");
        // Same singleton for the other interface factories.
        assert_eq!(steam_api64("SteamInternal_CreateInterface"), Some(obj));
    }
}
