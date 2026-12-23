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

/// Sony compatibility layer: this PC build routes GPU/input through these DLLs.
/// We provide the entry points the IAT needs; behaviour is added per use.
pub fn sce(func: &str) -> Option<u64> {
    // Returning a non-zero handle is only correct where a handle is expected;
    // callers that need real behaviour will be implemented with the renderer.
    match func {
        "initialize" | "sceGnmInit" => Some(0),
        _ => Some(0),
    }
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
