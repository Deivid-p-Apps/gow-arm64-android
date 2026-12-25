//! C runtime (CRT) shims the game imports through `api-ms-win-crt-*`, `msvcp140`
//! and `vcruntime140`. The bulk are plain C library functions; we implement the
//! ones the game actually imports, mapping the rest to honest failures.
//!
//! These are called from the import resolver in `win32.rs` with the Microsoft
//! x64 convention already decoded into `a0..a3` plus the guest stack.
//!
//! Pointer policy (build #155 post-mortem): once the engine's state degraded,
//! the game called CRT string/memory functions with wild pointers (0x80 etc.)
//! and `CStr::from_ptr`/raw copies faulted the HOST (the final SIGSEGV at
//! 0x80). Every guest pointer dereferenced here is validated with
//! `dispatch::plausible_mem` first; wild arguments answer with 0/empty instead
//! of killing the process.

use crate::dispatch::{plausible_mem, GowCpu};

/// Handle a CRT import by name. Returns true if handled.
pub unsafe fn call(cpu: *mut GowCpu, func: &str) -> bool {
    let c = &mut *cpu;
    let (a0, a1, a2, a3) = (c.gpr.rcx, c.gpr.rdx, c.gpr.r8, c.gpr.r9);
    // MS x64 float args/return live in xmm0/xmm1, NOT rcx/rax. The math
    // block read rcx and returned rax, so callers got their input back.
    let (x0, x1) = (c.xmm[0].0[0], c.xmm[1].0[0]);
    let ret = match func {
        // --- memory (vcruntime140) ---
        "memcpy" | "memmove" => {
            // memcpy(dst=a0, src=a1, n=a2): copy src -> dst. This was
            // reversed (dst -> src), corrupting both buffers.
            if plausible_mem(a0, a2) && plausible_mem(a1, a2) {
                std::ptr::copy(a1 as *const u8, a0 as *mut u8, a2 as usize);
            }
            a0
        }
        "memset" => {
            if plausible_mem(a0, a2) {
                std::ptr::write_bytes(a0 as *mut u8, a1 as u8, a2 as usize);
            }
            a0
        }
        "memcmp" => {
            if !(plausible_mem(a0, a2) && plausible_mem(a1, a2)) {
                0
            } else {
                let a = std::slice::from_raw_parts(a0 as *const u8, a2 as usize);
                let b = std::slice::from_raw_parts(a1 as *const u8, a2 as usize);
                match a.cmp(b) { std::cmp::Ordering::Less => -1i64 as u64, std::cmp::Ordering::Equal => 0, std::cmp::Ordering::Greater => 1 }
            }
        }
        "memchr" => {
            if !plausible_mem(a0, a2) {
                0
            } else {
                let s = std::slice::from_raw_parts(a0 as *const u8, a2 as usize);
                match s.iter().position(|&x| x == a1 as u8) {
                    Some(i) => a0 + i as u64,
                    None => 0,
                }
            }
        }
        // --- heap (api-ms-win-crt-heap) ---
        "malloc" => {
            let p = crate::win32::host_alloc(a0 as usize);
            if a0 >= (1024 * 1024) && std::env::var_os("GOW_MEMTRACE").is_some() {
                crate::glog!("[gow.malloc] {} KiB -> {:p}", a0 / 1024, p);
            }
            p as u64
        }
        "calloc" => {
            let n = (a0 as usize).saturating_mul(a1 as usize);
            let p = crate::win32::host_alloc(n);
            if !p.is_null() { std::ptr::write_bytes(p, 0, n); }
            p as u64
        }
        "realloc" => crate::win32::host_realloc(a0 as *mut u8, a1 as usize) as u64,
        "free" => { crate::win32::host_free(a0 as *mut u8); 0 }
        "_aligned_malloc" => crate::win32::host_alloc_aligned(a0 as usize, a1 as usize) as u64,
        "_aligned_free" => { crate::win32::host_free(a0 as *mut u8); 0 }
        // _aligned_realloc(mem, size, alignment): the alignment (R8) used to be
        // dropped, silently downgrading AVX-sized alignments to 16 bytes.
        "_aligned_realloc" => crate::win32::host_realloc_aligned(a0 as *mut u8, a1 as usize, a2 as usize) as u64,
        // setvbuf(stream, buf, mode, size): the CRT's stdio buffering is a host
        // detail; report success so callers don't take an error path.
        "setvbuf" | "_setvbuf" => 0,
        "_setmaxstdio" => a0, // returns the new max (or -1); accept it
        "strerror" => {
            static MSG: &[u8] = b"error\0";
            MSG.as_ptr() as u64
        }
        // --- strings ---
        "strcmp" | "_stricmp" | "_strcmp" => {
            let a = cstr(a0); let b = cstr(a1);
            let eq = if func == "_stricmp" { a.eq_ignore_ascii_case(&b) } else { a == b };
            if eq { 0 } else if a < b { -1i64 as u64 } else { 1 }
        }
        "strncmp" | "_strnicmp" => {
            let n = a2 as usize;
            let a = cstr(a0).chars().take(n).collect::<String>();
            let b = cstr(a1).chars().take(n).collect::<String>();
            let eq = if func == "_strnicmp" { a.eq_ignore_ascii_case(&b) } else { a == b };
            if eq { 0 } else if a < b { -1i64 as u64 } else { 1 }
        }
        "strcpy" => { unsafe_copy_cstr(a0, a1); a0 }
        "strcpy_s" => {
            // (dest, destsz, src): copy with bounds, NUL-terminate.
            let n = a2 as usize;
            let src = cstr(a1);
            let k = src.len().min(n.saturating_sub(1));
            if plausible_mem(a0, k as u64 + 1) {
                std::ptr::copy_nonoverlapping(src.as_ptr(), a0 as *mut u8, k);
                *(a0 as *mut u8).add(k) = 0;
            }
            0
        }
        "strncpy_s" => {
            // (dest, destsz, src, count)
            let destsz = a1 as usize;
            let count = a3 as usize;
            let src = cstr(a2);
            let k = count.min(src.len()).min(destsz.saturating_sub(1));
            if plausible_mem(a0, k as u64 + 1) {
                std::ptr::copy_nonoverlapping(src.as_ptr(), a0 as *mut u8, k);
                *(a0 as *mut u8).add(k) = 0;
            }
            0
        }
        "memcpy_s" => {
            let (dest, destsz, src, count) = (a0, a1 as usize, a2, a3 as usize);
            if count <= destsz && plausible_mem(dest, count as u64) && plausible_mem(src, count as u64) {
                std::ptr::copy_nonoverlapping(src as *const u8, dest as *mut u8, count);
            }
            0
        }
        // These _s copy/cat variants were return-0 stubs that copied
        // nothing: destination buffers stayed empty/zeroed.
        "wcscpy_s" | "wcsncpy_s" => {
            // wcscpy_s(dest, destsz, src); wcsncpy_s(dest, destsz, src, count)
            let destsz = a1 as usize;
            let count = if func == "wcsncpy_s" { a3 as usize } else { usize::MAX };
            let units: Vec<u16> = wcstr(a2).encode_utf16().take(count).collect();
            let k = units.len().min(destsz.saturating_sub(1));
            if destsz > 0 && plausible_mem(a0, (k as u64 + 1) * 2) {
                for i in 0..k { *((a0 + i as u64 * 2) as *mut u16) = units[i]; }
                *((a0 + k as u64 * 2) as *mut u16) = 0;
            }
            0
        }
        "wcscat_s" | "wcsncat_s" => {
            let destsz = a1 as usize;
            let count = if func == "wcsncat_s" { a3 as usize } else { usize::MAX };
            let cur: Vec<u16> = wcstr(a0).encode_utf16().collect();
            let add: Vec<u16> = wcstr(a2).encode_utf16().take(count).collect();
            let room = destsz.saturating_sub(1).saturating_sub(cur.len());
            let k = add.len().min(room);
            if plausible_mem(a0, (cur.len() + k + 1) as u64 * 2) {
                for i in 0..k { *((a0 + (cur.len() + i) as u64 * 2) as *mut u16) = add[i]; }
                *((a0 + (cur.len() + k) as u64 * 2) as *mut u16) = 0;
            }
            0
        }
        "strcat_s" | "strncat_s" => {
            let destsz = a1 as usize;
            let count = if func == "strncat_s" { a3 as usize } else { usize::MAX };
            let cur = cbytes(a0);
            let add: Vec<u8> = cbytes(a2).into_iter().take(count).collect();
            let room = destsz.saturating_sub(1).saturating_sub(cur.len());
            let k = add.len().min(room);
            if plausible_mem(a0, (cur.len() + k + 1) as u64) {
                std::ptr::copy_nonoverlapping(add.as_ptr(), (a0 + cur.len() as u64) as *mut u8, k);
                *((a0 + (cur.len() + k) as u64) as *mut u8) = 0;
            }
            0
        }
        "__stdio_common_vsprintf" | "__stdio_common_vsprintf_s"
        | "__stdio_common_vsnprintf" => {
            // (options, buffer, size, format, locale, va_list). This MUST
            // actually format: the engine builds its config path with
            // sprintf("%s%c%s", dir, '\\', "exec\\configuration.pcpath") and
            // the old return-0 stub left the buffer empty -> fopen("") ->
            // Async FileIO read failure -> 0xC0000409 fastfail -> degraded
            // init (alloc pool base ~0, shuffle loop). va_list is a guest
            // pointer to an array of 8-byte argument slots.
            let va = stack_qword(c.gpr.rsp, 0x30);
            let text = format_guest(&cstr(a3), va);
            let cap = a2 as usize;
            if cap > 0 && plausible_mem(a1, 1) {
                let bytes = text.as_bytes();
                let k = bytes.len().min(cap - 1);
                if plausible_mem(a1, k as u64 + 1) {
                    std::ptr::copy_nonoverlapping(bytes.as_ptr(), a1 as *mut u8, k);
                    *(a1 as *mut u8).add(k) = 0;
                }
            }
            text.len() as u64
        }
        "__stdio_common_vswprintf" | "__stdio_common_vswprintf_s" => {
            // (options, buffer, size, format, locale, va_list), wide out.
            let va = stack_qword(c.gpr.rsp, 0x30);
            let text = format_guest(&wcstr(a3), va);
            let cap = a2 as usize;
            if cap > 0 && plausible_mem(a1, 2) {
                for (i, ch) in text.chars().take(cap - 1).enumerate() {
                    if plausible_mem(a1 + i as u64 * 2, 2) {
                        *((a1 + i as u64 * 2) as *mut u16) = ch as u16;
                    }
                }
                let k = text.chars().count().min(cap - 1);
                if plausible_mem(a1 + k as u64 * 2, 2) {
                    *((a1 + k as u64 * 2) as *mut u16) = 0;
                }
            }
            text.chars().count() as u64
        }
        "__stdio_common_vfprintf" | "__stdio_common_vfprintf_s" => {
            // (options, stream, format, locale, va_list): log path only.
            let va = stack_qword(c.gpr.rsp, 0x28);
            let text = format_guest(&cstr(a2), va);
            crate::glog!("[gow.printf] {text}");
            text.len() as u64
        }
        "__stdio_common_vfscanf" | "__stdio_common_vsscanf" => 0,
        "strncpy" => { unsafe_copy_cstr_n(a0, a1, a2 as usize); a0 }
        "strlen" => cstr(a0).len() as u64,
        "strchr" => {
            let s = cstr(a0);
            match s.find(a1 as u8 as char) { Some(i) => a0 + i as u64, None => 0 }
        }
        "strrchr" => {
            let s = cstr(a0);
            match s.rfind(a1 as u8 as char) { Some(i) => a0 + i as u64, None => 0 }
        }
        "strstr" => {
            let s = cstr(a0); let sub = cstr(a1);
            match s.find(&sub) { Some(i) => a0 + i as u64, None => 0 }
        }
        // strpbrk/strspn/strcspn were unimplemented (return 0). Callers are
        // luaO_str2num ("nN"/"xX" probes) and luaL pattern detection, so
        // the stub mostly fell through to strtod; hex strings misparsed.
        "strpbrk" => {
            let idx = strpbrk_index(&cbytes(a0), &cbytes(a1));
            if std::env::var_os("GOW_INSTTRACE").is_some() {
                crate::glog!("[gow.crt] strpbrk({:?}, {:?}) -> {:?}", cstr(a0), cstr(a1), idx);
            }
            match idx { Some(i) => a0 + i as u64, None => 0 }
        }
        "strspn" => strspn_len(&cbytes(a0), &cbytes(a1)) as u64,
        "strcspn" => strcspn_len(&cbytes(a0), &cbytes(a1)) as u64,
        "strcoll" => {
            let a = cbytes(a0); let b = cbytes(a1);
            match a.cmp(&b) { std::cmp::Ordering::Less => -1i64 as u64, std::cmp::Ordering::Equal => 0, std::cmp::Ordering::Greater => 1 }
        }
        "strcat" => { let base = a0; let mut s = cstr(a0); s.push_str(&cstr(a1)); write_cstr_at(base, &s); base }
        "strncat" => { let base = a0; let mut s = cstr(a0); s.push_str(&cstr(a1).chars().take(a2 as usize).collect::<String>()); write_cstr_at(base, &s); base }
        "_strdup" => {
            let s = cbytes(a0);
            let p = crate::win32::host_alloc(s.len() + 1);
            if !p.is_null() {
                std::ptr::copy_nonoverlapping(s.as_ptr(), p, s.len());
                *p.add(s.len()) = 0;
            }
            p as u64
        }
        "_wcsdup" => {
            // Was sharing the narrow _strdup arm: duplicated only up to the
            // first zero byte of the UTF-16 text (i.e. one character).
            let s = wcstr(a0);
            let units: Vec<u16> = s.encode_utf16().collect();
            let p = crate::win32::host_alloc((units.len() + 1) * 2);
            if !p.is_null() {
                std::ptr::copy_nonoverlapping(units.as_ptr(), p as *mut u16, units.len());
                *(p as *mut u16).add(units.len()) = 0;
            }
            p as u64
        }
        "_strlwr" => { let s = cstr(a0).to_lowercase(); write_cstr_at(a0, &s); a0 }
        "_strupr" => { let s = cstr(a0).to_uppercase(); write_cstr_at(a0, &s); a0 }
        "_wcsupr" => {
            let s = wcstr(a0).to_uppercase();
            if plausible_mem(a0, 2) {
                for (i, u) in s.encode_utf16().enumerate() {
                    if plausible_mem(a0 + i as u64 * 2, 2) { *((a0 + i as u64 * 2) as *mut u16) = u; }
                }
            }
            a0
        }
        "_wcsicmp" | "_wcsnicmp" => {
            let n = if func == "_wcsnicmp" { a2 as usize } else { usize::MAX };
            let a: String = wcstr(a0).chars().take(n).collect::<String>().to_lowercase();
            let b: String = wcstr(a1).chars().take(n).collect::<String>().to_lowercase();
            match a.cmp(&b) { std::cmp::Ordering::Less => -1i64 as u64, std::cmp::Ordering::Equal => 0, std::cmp::Ordering::Greater => 1 }
        }
        "wcsnlen" => wcstr(a0).chars().take(a1 as usize).count() as u64,
        "wcsncpy" => {
            // (dest, src, n): copy up to n wide chars, NUL-pad to n.
            let units: Vec<u16> = wcstr(a1).encode_utf16().collect();
            let n = a2 as usize;
            if plausible_mem(a0, (n as u64).saturating_mul(2)) {
                for i in 0..n {
                    *((a0 + i as u64 * 2) as *mut u16) = if i < units.len() { units[i] } else { 0 };
                }
            }
            a0
        }
        // strtok was a return-0 stub: every token parse saw "no tokens".
        "strtok" => strtok_impl(a0, a1),
        "wcstok" => wcstok_impl(a0, a1, a2),
        // --- conversion ---
        "atoi" => parse_int_prefix(&cbytes(a0), 10).0 as u64,
        // strtod/strtol family: the endptr out-param was never written.
        // luaO_str2num does strtod(s,&end) then checks end!=s && *end==0;
        // with end left as stack garbage every tonumber() returned nil,
        // which sent banterzone's requirement parse ("0-15") into its
        // error path indexing the still-nil zoneObj (line 133).
        "atof" | "strtod" | "strtof" => {
            let (v, used) = parse_float_prefix(&cbytes(a0));
            if func != "atof" && plausible_mem(a1, 8) {
                *(a1 as *mut u64) = a0 + used as u64;
            }
            if func == "strtof" { (v as f32).to_bits() as u64 } else { v.to_bits() }
        }
        "strtol" | "strtoul" | "_strtoi64" => {
            let base = if func == "_strtoi64" { 10 } else { a2 as u32 };
            let (v, used) = parse_int_prefix(&cbytes(a0), base);
            if plausible_mem(a1, 8) {
                *(a1 as *mut u64) = a0 + used as u64;
            }
            v as u64
        }
        "_itoa" => {
            // (value, buffer, radix)
            let mut buf = match a2 as u32 { 16 => format!("{:x}", a0 as i64), 8 => format!("{:o}", a0 as i64), _ => format!("{}", a0 as i64) };
            buf.push('\0');
            if plausible_mem(a1, buf.len() as u64) {
                std::ptr::copy_nonoverlapping(buf.as_ptr(), a1 as *mut u8, buf.len());
            }
            a1
        }
        // --- math ---
        "sin" => f64::from_bits(x0).sin().to_bits(),
        "cos" => f64::from_bits(x0).cos().to_bits(),
        "tan" => f64::from_bits(x0).tan().to_bits(),
        "sinf" => (f32::from_bits(x0 as u32).sin() as f64).to_bits(),
        "cosf" => (f32::from_bits(x0 as u32).cos() as f64).to_bits(),
        "tanf" => (f32::from_bits(x0 as u32).tan() as f64).to_bits(),
        "atanf" => (f32::from_bits(x0 as u32).atan() as f64).to_bits(),
        "atan2f" => (f32::from_bits(x0 as u32).atan2(f32::from_bits(x1 as u32)) as f64).to_bits(),
        "asinf" => (f32::from_bits(x0 as u32).asin() as f64).to_bits(),
        "acosf" => (f32::from_bits(x0 as u32).acos() as f64).to_bits(),
        "sinhf" => (f32::from_bits(x0 as u32).sinh() as f64).to_bits(),
        "coshf" => (f32::from_bits(x0 as u32).cosh() as f64).to_bits(),
        "tanhf" => (f32::from_bits(x0 as u32).tanh() as f64).to_bits(),
        "fmod" => f64::from_bits(x0).rem_euclid(f64::from_bits(x1)).to_bits(),
        "fmodf" => ((f32::from_bits(x0 as u32) % f32::from_bits(x1 as u32)) as f64).to_bits(),
        "pow" => f64::from_bits(x0).powf(f64::from_bits(x1)).to_bits(),
        "powf" => (f32::from_bits(x0 as u32).powf(f32::from_bits(x1 as u32)) as f64).to_bits(),
        "exp" => f64::from_bits(x0).exp().to_bits(),
        "exp2f" => (f32::from_bits(x0 as u32).exp2() as f64).to_bits(),
        "expf" => (f32::from_bits(x0 as u32).exp() as f64).to_bits(),
        "logf" => (f32::from_bits(x0 as u32).ln() as f64).to_bits(),
        "log10" => f64::from_bits(x0).log10().to_bits(),
        "log10f" => (f32::from_bits(x0 as u32).log10() as f64).to_bits(),
        "log2f" => (f32::from_bits(x0 as u32).log2() as f64).to_bits(),
        "cbrtf" => (f32::from_bits(x0 as u32).cbrt() as f64).to_bits(),
        "roundf" => (f32::from_bits(x0 as u32).round() as f64).to_bits(),
        "sqrt" | "sqrtf" => (f64::from_bits(x0).sqrt()).to_bits(),
        "ldexp" => {
            // (double, int)
            let x = f64::from_bits(x0);
            let e = a1 as i32;
            (x * 2f64.powi(e)).to_bits()
        }
        "frexp" => {
            // frexp(double, int*): xmm0 in/out, rdx=&exp. Was unimplemented:
            // mantissa=input, exp=stack garbage, 50x at end of loading.
            let x = f64::from_bits(x0);
            let (m, e) = if x == 0.0 || !x.is_finite() { (x, 0) } else {
                let bits = x.to_bits();
                let mut e = ((bits >> 52) & 0x7ff) as i32;
                let m = if e == 0 {
                    // subnormal: normalize via scaling
                    let y = x * 2f64.powi(64);
                    let b = y.to_bits();
                    e = ((b >> 52) & 0x7ff) as i32 - 64;
                    f64::from_bits((b & !(0x7ffu64 << 52)) | (1022u64 << 52))
                } else {
                    f64::from_bits((bits & !(0x7ffu64 << 52)) | (1022u64 << 52))
                };
                (m, e - 1022)
            };
            if plausible_mem(a1, 4) { *(a1 as *mut i32) = e; }
            m.to_bits()
        }
        "modf" => {
            let x = f64::from_bits(x0);
            if plausible_mem(a1, 8) { *(a1 as *mut u64) = x.trunc().to_bits(); }
            x.fract().to_bits()
        }
        "fabs" => f64::from_bits(x0).abs().to_bits(),
        "fabsf" => (f32::from_bits(x0 as u32).abs() as f64).to_bits(),
        "floor" => f64::from_bits(x0).floor().to_bits(),
        "ceil" => f64::from_bits(x0).ceil().to_bits(),
        "floorf" => (f32::from_bits(x0 as u32).floor() as f64).to_bits(),
        "ceilf" => (f32::from_bits(x0 as u32).ceil() as f64).to_bits(),
        "atan" => f64::from_bits(x0).atan().to_bits(),
        "atan2" => f64::from_bits(x0).atan2(f64::from_bits(x1)).to_bits(),
        "asin" => f64::from_bits(x0).asin().to_bits(),
        "acos" => f64::from_bits(x0).acos().to_bits(),
        "log" => f64::from_bits(x0).ln().to_bits(),
        "log2" => f64::from_bits(x0).log2().to_bits(),
        "_finite" => {
            let x = f64::from_bits(x0);
            1 // finite; also used for +inf/-inf/nan checks elsewhere
        }
        // --- utility ---
        "rand" => { (next_rand() % 0x7fff) as u64 }
        "srand" => 0,
        // --- time ---
        "_time64" => {
            let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
            if plausible_mem(a0, 8) { *(a0 as *mut i64) = t as i64; }
            t
        }
        // --- C/C++ startup: run static initializers (the path to main) ---
        "_initterm" | "_initterm_e" => {
            let mut p = a0;
            let end = a1;
            let mut count = 0u64;
            while p + 8 <= end {
                if !plausible_mem(p, 8) { break; }
                let fva = *(p as *const u64);
                if fva != 0 {
                    call_guest(cpu, fva);
                    count += 1;
                }
                p += 8;
            }
            crate::glog!("[gow.crt] _initterm ran {count} initializers");
            0
        }
        "_crt_atexit" | "atexit" | "_register_onexit_function" | "_execute_onexit_table"
        | "_initialize_onexit_table" | "_crt_at_quick_exit" => 0,
        "_set_app_type" | "_set_abort_behavior" | "_set_invalid_parameter_handler"
        | "_set_purecall_handler" | "set_terminate" | "set_unexpected"
        | "_controlfp" | "_set_new_mode" | "_configthreadlocale" => 0,
        "_getpid" => std::process::id() as u64,
        // _beginthreadex(security, stack_size, start_address, arg, initflag, thrdaddr):
        // start in R8, arg in R9, initflag is the 5th arg (on the shadow stack).
        // Returns a REAL thread handle (D019): the old code returned a constant
        // 0x1234, so the engine's ResumeThread/GetThreadId/WaitForSingleObject on
        // worker handles were operating on garbage. Routed through the
        // ThreadTable when the resolver is installed (device); the host-test
        // fallback keeps the old spawn. CREATE_SUSPENDED (initflag & 4) is
        // honoured: the engine creates job workers suspended, fills their job
        // structs, then resumes them (D038).
        "_beginthreadex" => {
            // initflag is the 5th argument: MS x64 puts it at [rsp+0x28] after
            // the return address + 4 shadow slots.
            let initflag = if plausible_mem(c.gpr.rsp + 0x28, 4) {
                *((c.gpr.rsp + 0x28) as *const u32) as u64
            } else { 0 };
            let slot10 = if plausible_mem(a3 + 0x10, 8) { *((a3 + 0x10) as *const u64) } else { 0 };
            let slot18 = if plausible_mem(a3 + 0x18, 8) { *((a3 + 0x18) as *const u64) } else { 0 };
            crate::glog!("[gow.crt] _beginthreadex start=0x{a2:x} arg=0x{a3:x} initflag=0x{initflag:x} [arg+0x10]=0x{slot10:x} [arg+0x18]=0x{slot18:x}");
            spawn_guest_thread(cpu, a2, a3, initflag & 0x4 != 0)
        }
        "_endthreadex" | "_cexit" | "_c_exit" => 0,
        // exit/_exit must not return: a no-op let the guest limp past a
        // failed init and shut down over never-constructed objects.
        "exit" | "_exit" | "_Exit" | "quick_exit" => {
            crate::glog!("[gow.crt] {func}({a0}) caller_rva=0x{:x} -> exiting",
                crate::crashlog::current_rva());
            std::process::exit(a0 as i32);
        }
        "_get_narrow_winmain_command_line" => {
            let s = b"GoW.exe\0";
            let p = crate::win32::host_alloc(s.len());
            if !p.is_null() {
                std::ptr::copy_nonoverlapping(s.as_ptr(), p, s.len());
            }
            p as u64
        }
        "_initialize_narrow_environment" | "_configure_narrow_argv" => 0,
        "_invalid_parameter_noinfo" => 0,
        // abort/_invalid_parameter_noinfo_noreturn must not return: Lua
        // panic handler called abort, we returned, error cascade ran on
        // destroyed state and spun in luaV_execute with L=string ptr.
        "abort" | "_invalid_parameter_noinfo_noreturn" => {
            crate::glog!("[gow.crt] {func}() caller_rva=0x{:x} -> exiting",
                crate::crashlog::current_rva());
            std::process::exit(134);
        }
        "_seh_filter_exe" | "_seh_filter_dll" => 0,
        "__sys_nerr" => 0,
        // errno accessors: return the ADDRESS of a stable per-process int (the
        // CRT stores through it). The old unimplemented answer returned 0, so
        // `*_errno() = x` wrote to the null page (a badstore/0-addr fault) and
        // errno reads always yielded 0.
        "_errno" | "__acrt_errno" => {
            static ERRNO: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);
            &ERRNO as *const _ as u64
        }
        "__doserrno" | "_get_doserrno" => {
            static DOSERR: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);
            &DOSERR as *const _ as u64
        }
        "__acrt_iob_func" => 0x0000_0c00_0000_0000 + a0 * 0x100, // stable fake FILE*
        "_set_fmode" => 0,
        "__p__commode" => {
            // Return a pointer to a stable int holding the commode (0 = text).
            static COMMODE: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);
            &COMMODE as *const _ as u64
        }
        "qsort" => {
            // (base, count, width, compare). Insertion sort using the guest
            // comparator (a function pointer we call back into).
            let (base, count, width, cmp) = (a0, a1 as usize, a2 as usize, a3);
            if width != 0 && count > 1 && plausible_mem(base, count.saturating_mul(width) as u64) {
                for i in 1..count {
                    let mut j = i;
                    while j > 0 {
                        let pa = base + ((j - 1) * width) as u64;
                        let pb = base + (j * width) as u64;
                        let r = call_guest_i64(cpu, cmp, pa, pb);
                        if r <= 0 { break; }
                        swap_bytes(pa, pb, width);
                        j -= 1;
                    }
                }
            }
            0
        }
        "bsearch" | "bsearch_s" => {
            // bsearch(key, base, num, size, compar): compar is the 5th arg
            // (stack rsp+0x28). Was unimplemented -> NULL for every lookup
            // (174 calls during Hero wad parse), so sorted-table lookups
            // silently failed. bsearch_s adds context as 6th arg and the
            // comparator takes (context, key, elem).
            let (key, base, num, size) = (a0, a1, a2 as usize, a3 as usize);
            let cmp = stack_qword(c.gpr.rsp, 0x28);
            let ctx = stack_qword(c.gpr.rsp, 0x30);
            let mut found = 0u64;
            if size != 0 && num != 0 && cmp != 0
                && plausible_mem(base, num.saturating_mul(size) as u64)
            {
                let secure = func == "bsearch_s";
                if let Some(mid) = bsearch_index(num, |mid| {
                    let elem = base + (mid * size) as u64;
                    if secure {
                        call_guest_i64_3(cpu, cmp, ctx, key, elem)
                    } else {
                        call_guest_i64(cpu, cmp, key, elem)
                    }
                }) {
                    found = base + (mid * size) as u64;
                }
            }
            found
        }
        "_Mtx_init_in_situ" | "_Mtx_destroy_in_situ" => 0,
        "_Mtx_lock" | "_Mtx_unlock" => 0,
        "_Mtx_init" | "_Mtx_destroy" => 0,
        // --- setjmp/longjmp (save/restore the guest register file) ---
        "__intrinsic_setjmp" | "_setjmp" | "setjmp" => {
            // Save the guest state into the jmp_buf. Layout (our own, 64 bytes):
            // [0..8)=RSP after return, [8..16)=return RVA, [16..144)=GPRs.
            let buf = a0;
            if !plausible_mem(buf, 152) { c.gpr.rax = 0; return true; }
            // The return RVA is the value just pushed by the guest call; read the
            // caller's return address from the guest stack top.
            let ret_addr_va = if plausible_mem(c.gpr.rsp + 8, 8) { *((c.gpr.rsp + 8) as *const u64) } else { 0 };
            *(buf as *mut u64) = c.gpr.rsp + 16; // resume stack
            *((buf as *mut u8).add(8) as *mut u64) = ret_addr_va;
            let gprs = (buf as *mut u8).add(16) as *mut u64;
            for (i, v) in [c.gpr.rax, c.gpr.rbx, c.gpr.rcx, c.gpr.rdx, c.gpr.rsi, c.gpr.rdi,
                           c.gpr.rbp, c.gpr.rsp, c.gpr.r8, c.gpr.r9, c.gpr.r10, c.gpr.r11,
                           c.gpr.r12, c.gpr.r13, c.gpr.r14, c.gpr.r15].iter().enumerate() {
                *gprs.add(i) = *v;
            }
            0
        }
        "longjmp" | "_longjmp" => {
            let buf = a0;
            if !plausible_mem(buf, 16) { c.gpr.rax = 1; return true; }
            let val = if a1 == 0 { 1 } else { a1 };
            c.gpr.rsp = *(buf as *const u64);
            c.gpr.rax = val;
            // Resume at the saved return RVA via the dispatcher.
            let ret_va = *((buf as *const u8).add(8) as *const u64);
            if ret_va >= c.image_base && ret_va < c.image_base + c.image_size {
                c.next_rva = (ret_va - c.image_base) as u32;
            }
            val
        }
        "__C_specific_handler" | "__CxxFrameHandler3" => return false, // SEH/C++ exceptions unimplemented
        // --- environment / locale / narrow-wide conversion ---
        // These were logged "unimplemented" during boot. Returning 0 for getenv
        // is correct (no env vars set); the conversions must not leave RAX as
        // garbage.
        "getenv" | "_wgetenv" => 0,
        "tolower" => if (b'A' as u64..=b'Z' as u64).contains(&a0) { a0 + 32 } else { a0 },
        "toupper" => if (b'a' as u64..=b'z' as u64).contains(&a0) { a0 - 32 } else { a0 },
        "isdigit" => ((b'0' as u64..=b'9' as u64).contains(&a0)) as u64,
        "isalpha" => ((b'a' as u64..=b'z' as u64).contains(&a0) || (b'A' as u64..=b'Z' as u64).contains(&a0)) as u64,
        "isalnum" => ((b'0' as u64..=b'9' as u64).contains(&a0) || (b'a' as u64..=b'z' as u64).contains(&a0) || (b'A' as u64..=b'Z' as u64).contains(&a0)) as u64,
        "isspace" => matches!(a0, 9..=13 | 32) as u64,
        "isupper" => ((b'A' as u64..=b'Z' as u64).contains(&a0)) as u64,
        "islower" => ((b'a' as u64..=b'z' as u64).contains(&a0)) as u64,
        "isxdigit" => ((b'0' as u64..=b'9' as u64).contains(&a0) || (b'a' as u64..=b'f' as u64).contains(&a0) || (b'A' as u64..=b'F' as u64).contains(&a0)) as u64,
        "ispunct" => ((33..=47).contains(&a0) || (58..=64).contains(&a0) || (91..=96).contains(&a0) || (123..=126).contains(&a0)) as u64,
        "isprint" => ((32..=126).contains(&a0)) as u64,
        "isgraph" => ((33..=126).contains(&a0)) as u64,
        "iscntrl" => (a0 < 32 || a0 == 127) as u64,
        // C signatures: wcstombs(char* dst, const wchar_t* src, size_t n)
        // and mbstowcs(wchar_t* dst, const char* src, size_t n) — dst is a0.
        // The previous handler read src from a0 and wrote to a1, corrupting
        // the wide path buffer in the f_40ef50 boot path.
        "wcstombs" => {
            if !plausible_mem(a0, 1) { 0 } else {
                let mut n = 0u64;
                while n + 1 < a2 && plausible_mem(a1 + n * 2, 2) {
                    let w = *((a1 + n * 2) as *const u16);
                    if w == 0 { break; }
                    let ch = if w < 0x80 { w as u8 } else { b'?' };
                    *((a0 + n) as *mut u8) = ch;
                    n += 1;
                }
                *((a0 + n) as *mut u8) = 0;
                n
            }
        }
        "mbstowcs" => {
            if !plausible_mem(a0, 2) { 0 } else {
                let mut n = 0u64;
                while n + 1 < a2 && plausible_mem(a1 + n, 1) {
                    let ch = *((a1 + n) as *const u8);
                    if ch == 0 { break; }
                    *((a0 + n * 2) as *mut u16) = ch as u16;
                    n += 1;
                }
                *((a0 + n * 2) as *mut u16) = 0;
                n
            }
        }
        // _s variants: wcstombs_s(size_t* pRet, char* dst, size_t dstSize,
        // const wchar_t* src, size_t count); mbstowcs_s analogous.
        "wcstombs_s" | "mbstowcs_s" => {
            let wide_src = func == "wcstombs_s";
            let (dst, dst_size, src) = (a1, a2, a3);
            let mut n = 0u64;
            if plausible_mem(dst, 1) {
                while n + 1 < dst_size {
                    let ch: u16 = if wide_src {
                        if !plausible_mem(src + n * 2, 2) { break; }
                        *((src + n * 2) as *const u16)
                    } else {
                        if !plausible_mem(src + n, 1) { break; }
                        *((src + n) as *const u8) as u16
                    };
                    if ch == 0 { break; }
                    if wide_src {
                        *((dst + n) as *mut u8) = if ch < 0x80 { ch as u8 } else { b'?' };
                    } else if plausible_mem(dst + n * 2, 2) {
                        *((dst + n * 2) as *mut u16) = ch;
                    }
                    n += 1;
                }
                if wide_src { *((dst + n) as *mut u8) = 0; }
                else if plausible_mem(dst + n * 2, 2) { *((dst + n * 2) as *mut u16) = 0; }
            }
            if plausible_mem(a0, 8) { *(a0 as *mut u64) = n; }
            0 // errno_t success
        }
        _ => return false,
    };
    // Float-returning CRT functions return in xmm0 (MS x64); mirror there
    // as well as rax so both conventions read the right value.
    if matches!(func, "sin"|"cos"|"tan"|"sinf"|"cosf"|"tanf"|"atanf"|"atan2f"|"asinf"|"acosf"
        |"sinhf"|"coshf"|"tanhf"|"fmod"|"fmodf"|"pow"|"powf"|"exp"|"exp2f"|"expf"|"logf"
        |"log10"|"log10f"|"log2f"|"cbrtf"|"roundf"|"sqrt"|"sqrtf"|"ldexp"|"frexp"|"modf"
        |"fabs"|"fabsf"|"floor"|"ceil"|"floorf"|"ceilf"|"atan"|"atan2"|"asin"|"acos"
        |"log"|"log2"|"atof"|"strtod"|"strtof") {
        c.xmm[0].0[0] = ret;
    }
    c.gpr.rax = ret;
    true
}

/// Call a guest function by absolute VA, running it to completion through the
/// dispatcher. Used by `_initterm` to run the game's static initializers.
unsafe fn call_guest(cpu: *mut GowCpu, va: u64) {
    let c = &mut *cpu;
    if va >= c.image_base && va < c.image_base + c.image_size {
        let rva = (va - c.image_base) as u32;
        // Recursively drive the guest function; it returns via gow_ret to a
        // sentinel we push here.
        crate::dispatch::gow_run(cpu, rva);
    }
}

/// Spawn a guest thread that runs the function at `start_va` with `arg` in RCX.
/// Returns the thread handle (D019): routed through the ThreadTable when the
/// import resolver is installed (device runs), so ResumeThread/
/// WaitForSingleObject/GetThreadId work on the handle; the host-test fallback
/// spawns directly and returns the old fake handle. When `suspended` (from
/// _beginthreadex's initflag CREATE_SUSPENDED), the thread blocks until
/// ResumeThread — the engine creates its job workers suspended, fills their
/// job structs, then resumes them (D038).
unsafe fn spawn_guest_thread(cpu: *mut GowCpu, start_va: u64, arg: u64, suspended: bool) -> u64 {
    let c = &*cpu;
    if start_va < c.image_base || start_va >= c.image_base + c.image_size {
        return 0;
    }
    let rva = (start_va - c.image_base) as u32;
    if let Some(r) = crate::dispatch::import_resolver() {
        return r.threads.spawn_ex(cpu, rva as u64, arg, suspended);
    }
    let base = c.image_base;
    let size = c.image_size as usize;
    let map: Vec<(u32, crate::dispatch::GowFunc)> = c.func_map.iter().map(|(k, v)| (*k, *v)).collect();
    std::thread::spawn(move || {
        let mut cpu = GowCpu::new(base, size);
        for (r, f) in map { cpu.func_map.insert(r, f); }
        cpu.gpr.rcx = arg;
        crate::glog!("[gow.crt] _beginthreadex start rva=0x{rva:x}");
        unsafe { crate::dispatch::gow_run(cpu.as_mut() as *mut GowCpu, rva) };
    });
    0x1234
}

/// Read a guest C string. Wild pointers (null page, kernel range, wrap-around)
/// return an empty string instead of faulting the host: after the engine's
/// state degraded (build #155) the game called CRT string functions with
/// pointers like 0x80 — `CStr::from_ptr(0x80)` was the SIGSEGV at 0x80.
/// strtod prefix parse: returns (value, bytes consumed). Consumed is 0
/// when no valid number is present (endptr must then equal the input).
fn parse_float_prefix(s: &[u8]) -> (f64, usize) {
    let mut i = 0;
    while i < s.len() && matches!(s[i], b' ' | b'\t' | b'\n' | 11 | 12 | b'\r') { i += 1; }
    let start = i;
    if i < s.len() && (s[i] == b'+' || s[i] == b'-') { i += 1; }
    let rest = &s[i..];
    let lower: Vec<u8> = rest.iter().take(8).map(|b| b.to_ascii_lowercase()).collect();
    if lower.starts_with(b"infinity") || lower.starts_with(b"inf") {
        let n = if lower.starts_with(b"infinity") { 8 } else { 3 };
        let v = if start < s.len() && s[start] == b'-' { f64::NEG_INFINITY } else { f64::INFINITY };
        return (v, i + n);
    }
    if lower.starts_with(b"nan") {
        return (f64::NAN, i + 3);
    }
    // Hex float: 0x<hex>[.<hex>][p<exp>]
    if rest.len() > 2 && rest[0] == b'0' && (rest[1] == b'x' || rest[1] == b'X') {
        let mut j = i + 2;
        let mut mant = 0f64;
        let mut digits = 0usize;
        while j < s.len() && (s[j] as char).is_ascii_hexdigit() {
            mant = mant * 16.0 + (s[j] as char).to_digit(16).unwrap() as f64;
            j += 1; digits += 1;
        }
        if j < s.len() && s[j] == b'.' {
            let mut k = j + 1;
            let mut frac = 0f64;
            let mut scale = 1f64;
            while k < s.len() && (s[k] as char).is_ascii_hexdigit() {
                scale /= 16.0;
                frac += (s[k] as char).to_digit(16).unwrap() as f64 * scale;
                k += 1; digits += 1;
            }
            if digits > 0 { mant += frac; j = k; }
        }
        if digits == 0 {
            // "0x" with no hex digits parses as plain 0.
            return (0.0, i + 1);
        }
        if j < s.len() && (s[j] == b'p' || s[j] == b'P') {
            let mut k = j + 1;
            let mut neg = false;
            if k < s.len() && (s[k] == b'+' || s[k] == b'-') { neg = s[k] == b'-'; k += 1; }
            let estart = k;
            let mut e = 0i32;
            while k < s.len() && s[k].is_ascii_digit() { e = e * 10 + (s[k] - b'0') as i32; k += 1; }
            if k > estart {
                mant *= 2f64.powi(if neg { -e } else { e });
                j = k;
            }
        }
        if start < s.len() && s[start] == b'-' { mant = -mant; }
        return (mant, j);
    }
    let mut j = i;
    let mut digits = 0usize;
    while j < s.len() && s[j].is_ascii_digit() { j += 1; digits += 1; }
    if j < s.len() && s[j] == b'.' {
        let mut k = j + 1;
        let mut frac_digits = 0usize;
        while k < s.len() && s[k].is_ascii_digit() { k += 1; frac_digits += 1; }
        if digits > 0 || frac_digits > 0 {
            digits += frac_digits;
            j = k;
        }
    }
    if digits == 0 { return (0.0, 0); }
    if j < s.len() && (s[j] == b'e' || s[j] == b'E') {
        let mut k = j + 1;
        if k < s.len() && (s[k] == b'+' || s[k] == b'-') { k += 1; }
        let estart = k;
        while k < s.len() && s[k].is_ascii_digit() { k += 1; }
        if k > estart { j = k; }
    }
    let text = std::str::from_utf8(&s[start..j]).unwrap_or("0");
    (text.parse::<f64>().unwrap_or(0.0), j)
}

/// strtol prefix parse with base 0 (auto 0x/octal) or 2..=36.
fn parse_int_prefix(s: &[u8], base: u32) -> (i64, usize) {
    let mut i = 0;
    while i < s.len() && matches!(s[i], b' ' | b'\t' | b'\n' | 11 | 12 | b'\r') { i += 1; }
    let mut neg = false;
    if i < s.len() && (s[i] == b'+' || s[i] == b'-') { neg = s[i] == b'-'; i += 1; }
    let mut base = base;
    if (base == 0 || base == 16) && i + 2 < s.len() + 1 && i + 1 < s.len()
        && s[i] == b'0' && (s[i + 1] == b'x' || s[i + 1] == b'X')
        && i + 2 < s.len() && (s[i + 2] as char).is_ascii_hexdigit()
    {
        base = 16;
        i += 2;
    } else if base == 0 {
        base = if i < s.len() && s[i] == b'0' { 8 } else { 10 };
    }
    if !(2..=36).contains(&base) { return (0, 0); }
    let start_digits = i;
    let mut v: i128 = 0;
    while i < s.len() {
        match (s[i] as char).to_digit(base) {
            Some(d) => { v = v.saturating_mul(base as i128).saturating_add(d as i128); i += 1; }
            None => break,
        }
    }
    if i == start_digits { return (0, 0); }
    let v = if neg { -v } else { v };
    (v.clamp(i64::MIN as i128, i64::MAX as i128) as i64, i)
}

fn cbytes(ptr: u64) -> Vec<u8> {
    if !plausible_mem(ptr, 1) { return Vec::new(); }
    unsafe {
        let mut v = Vec::new();
        let mut p = ptr as *const u8;
        loop {
            if !plausible_mem(p as u64, 1) { break; }
            let ch = *p;
            if ch == 0 { break; }
            v.push(ch);
            p = p.add(1);
            if v.len() > 65536 { break; }
        }
        v
    }
}

fn strpbrk_index(s: &[u8], accept: &[u8]) -> Option<usize> {
    s.iter().position(|b| accept.contains(b))
}
fn strspn_len(s: &[u8], accept: &[u8]) -> usize {
    s.iter().take_while(|b| accept.contains(b)).count()
}
fn strcspn_len(s: &[u8], reject: &[u8]) -> usize {
    s.iter().take_while(|b| !reject.contains(b)).count()
}

thread_local! {
    static STRTOK_STATE: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// strtok(str, delim): destructive tokeniser with per-thread saved state,
/// exactly like MSVC. Returns 0 when no token remains.
unsafe fn strtok_impl(str_ptr: u64, delim_ptr: u64) -> u64 {
    let delim = cbytes(delim_ptr);
    let mut p = if str_ptr != 0 { str_ptr } else { STRTOK_STATE.with(|s| s.get()) };
    if p == 0 || !plausible_mem(p, 1) { return 0; }
    // Skip leading delimiters.
    loop {
        if !plausible_mem(p, 1) { STRTOK_STATE.with(|s| s.set(0)); return 0; }
        let ch = *(p as *const u8);
        if ch == 0 { STRTOK_STATE.with(|s| s.set(p)); return 0; }
        if !delim.contains(&ch) { break; }
        p += 1;
    }
    let start = p;
    loop {
        if !plausible_mem(p, 1) { STRTOK_STATE.with(|s| s.set(0)); break; }
        let ch = *(p as *const u8);
        if ch == 0 { STRTOK_STATE.with(|s| s.set(p)); break; }
        if delim.contains(&ch) {
            *(p as *mut u8) = 0;
            STRTOK_STATE.with(|s| s.set(p + 1));
            break;
        }
        p += 1;
    }
    start
}

/// wcstok(str, delim, context): MSVC wide tokeniser; state lives in
/// *context when given, else a per-thread cell.
unsafe fn wcstok_impl(str_ptr: u64, delim_ptr: u64, ctx_ptr: u64) -> u64 {
    thread_local! {
        static WCTOK_STATE: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    }
    let delim: Vec<u16> = wcstr(delim_ptr).encode_utf16().collect();
    let saved = if plausible_mem(ctx_ptr, 8) { *(ctx_ptr as *const u64) } else { WCTOK_STATE.with(|s| s.get()) };
    let mut p = if str_ptr != 0 { str_ptr } else { saved };
    let store = |v: u64| {
        if plausible_mem(ctx_ptr, 8) { *(ctx_ptr as *mut u64) = v; }
        WCTOK_STATE.with(|s| s.set(v));
    };
    if p == 0 || !plausible_mem(p, 2) { return 0; }
    loop {
        if !plausible_mem(p, 2) { store(0); return 0; }
        let ch = *(p as *const u16);
        if ch == 0 { store(p); return 0; }
        if !delim.contains(&ch) { break; }
        p += 2;
    }
    let start = p;
    loop {
        if !plausible_mem(p, 2) { store(0); break; }
        let ch = *(p as *const u16);
        if ch == 0 { store(p); break; }
        if delim.contains(&ch) {
            *(p as *mut u16) = 0;
            store(p + 2);
            break;
        }
        p += 2;
    }
    start
}

fn cstr(ptr: u64) -> String {
    if !plausible_mem(ptr, 1) { return String::new(); }
    unsafe {
        // Byte-wise scan with a per-byte plausibility guard: even a
        // plausible-but-unmapped pointer cannot crash the host here.
        let mut v = Vec::new();
        let mut p = ptr as *const u8;
        loop {
            if !plausible_mem(p as u64, 1) { break; }
            let ch = *p;
            if ch == 0 { break; }
            v.push(ch);
            p = p.add(1);
            if v.len() > 4096 { break; }
        }
        String::from_utf8_lossy(&v).into_owned()
    }
}

/// CRT comparators (qsort/bsearch) return `int` in EAX. The guest writes
/// eax=-1 zero-extended (rax=0x00000000ffffffff); reading rax as i64 made
/// every negative result +4294967295, so bsearch never went left and
/// qsort never broke on -1. Attribute LUT lookups (usePlayer/useSon in
/// banterzone) silently missed and delivered nil.
fn guest_cmp_result(rax: u64) -> i64 {
    (rax as u32 as i32) as i64
}

/// Call a guest function (by absolute VA) with two args, returning its RAX as
/// i64. Used by qsort's comparator callback.
unsafe fn call_guest_i64(cpu: *mut GowCpu, va: u64, a: u64, b: u64) -> i64 {
    if va == 0 { return 0; }
    let c = &mut *cpu;
    if va < c.image_base || va >= c.image_base + c.image_size { return 0; }
    let rva = (va - c.image_base) as u32;
    let save = c.gpr;
    c.gpr.rcx = a;
    c.gpr.rdx = b;
    crate::dispatch::gow_run(cpu, rva);
    let r = guest_cmp_result(c.gpr.rax);
    c.gpr = save;
    r
}

/// Three-arg variant for bsearch_s's comparator (context, key, elem).
unsafe fn call_guest_i64_3(cpu: *mut GowCpu, va: u64, a: u64, b: u64, d: u64) -> i64 {
    if va == 0 { return 0; }
    let c = &mut *cpu;
    if va < c.image_base || va >= c.image_base + c.image_size { return 0; }
    let rva = (va - c.image_base) as u32;
    let save = c.gpr;
    c.gpr.rcx = a;
    c.gpr.rdx = b;
    c.gpr.r8 = d;
    crate::dispatch::gow_run(cpu, rva);
    let r = guest_cmp_result(c.gpr.rax);
    c.gpr = save;
    r
}

/// Binary search over `num` sorted elements; `cmp(mid)` compares the key
/// against element `mid` (<0 key before, 0 equal, >0 key after).
fn bsearch_index(num: usize, mut cmp: impl FnMut(usize) -> i64) -> Option<usize> {
    let (mut lo, mut hi) = (0usize, num);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        match cmp(mid) {
            0 => return Some(mid),
            r if r < 0 => hi = mid,
            _ => lo = mid + 1,
        }
    }
    None
}

fn swap_bytes(a: u64, b: u64, n: usize) {
    unsafe {
        for i in 0..n {
            let pa = (a as *mut u8).add(i);
            let pb = (b as *mut u8).add(i);
            std::ptr::swap(pa, pb);
        }
    }
}

unsafe fn unsafe_copy_cstr(dst: u64, src: u64) {
    let s = cstr(src);
    if !plausible_mem(dst, s.len() as u64 + 1) { return; }
    std::ptr::copy_nonoverlapping(s.as_ptr(), dst as *mut u8, s.len());
    *(dst as *mut u8).add(s.len()) = 0;
}
unsafe fn unsafe_copy_cstr_n(dst: u64, src: u64, n: usize) {
    let s = cstr(src);
    let k = s.len().min(n);
    if !plausible_mem(dst, n as u64) { return; }
    std::ptr::copy_nonoverlapping(s.as_ptr(), dst as *mut u8, k);
    for i in k..n { *(dst as *mut u8).add(i) = 0; }
}
fn write_cstr_at(ptr: u64, s: &str) {
    if !plausible_mem(ptr, s.len() as u64 + 1) { return; }
    unsafe {
        std::ptr::copy_nonoverlapping(s.as_ptr(), ptr as *mut u8, s.len());
        *(ptr as *mut u8).add(s.len()) = 0;
    }
}

static RAND_STATE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0x2545F4914F6CDD1D);
fn next_rand() -> u64 {
    use std::sync::atomic::Ordering;
    let mut x = RAND_STATE.load(Ordering::Relaxed);
    x ^= x << 13; x ^= x >> 7; x ^= x << 17;
    RAND_STATE.store(x, Ordering::Relaxed);
    x
}

fn stack_qword(rsp: u64, off: u64) -> u64 {
    if plausible_mem(rsp + off, 8) {
        unsafe { *((rsp + off) as *const u64) }
    } else {
        0
    }
}

fn wcstr(ptr: u64) -> String {
    if !plausible_mem(ptr, 2) {
        return String::new();
    }
    let mut s = String::new();
    let mut i = 0u64;
    while plausible_mem(ptr + i * 2, 2) && i < 4096 {
        let w = unsafe { *((ptr + i * 2) as *const u16) };
        if w == 0 {
            break;
        }
        s.push(char::from_u32(w as u32).unwrap_or('?'));
        i += 1;
    }
    s
}

/// Minimal printf engine over a guest va_list (array of 8-byte slots; floats
/// arrive promoted to double bits). Supports %s %ls %c %d %i %u %x %X %o %p
/// %f %e %g %% with flags/width/precision and length modifiers — enough for
/// path building and logging, which is what the boot path uses it for.
fn format_guest(fmt: &str, va: u64) -> String {
    let mut args: Vec<u64> = Vec::new();
    if va != 0 {
        for i in 0..32u64 {
            if !plausible_mem(va + i * 8, 8) {
                break;
            }
            args.push(unsafe { *((va + i * 8) as *const u64) });
        }
    }
    format_with_args(fmt, &args, &|p| cstr(p), &|p| wcstr(p))
}

fn format_with_args(
    fmt: &str,
    args: &[u64],
    read_str: &dyn Fn(u64) -> String,
    read_wstr: &dyn Fn(u64) -> String,
) -> String {
    let b = fmt.as_bytes();
    let mut out = String::new();
    let mut ai = 0usize;
    let mut next = |ai: &mut usize| -> u64 {
        let v = args.get(*ai).copied().unwrap_or(0);
        *ai += 1;
        v
    };
    let mut i = 0usize;
    while i < b.len() {
        if b[i] != b'%' {
            // Copy one UTF-8 char.
            let s = &fmt[i..];
            let ch = s.chars().next().unwrap_or('?');
            out.push(ch);
            i += ch.len_utf8();
            continue;
        }
        i += 1;
        if i >= b.len() {
            break;
        }
        if b[i] == b'%' {
            out.push('%');
            i += 1;
            continue;
        }
        // flags
        let mut zero = false;
        let mut left = false;
        let mut plus = false;
        while i < b.len() && matches!(b[i], b'-' | b'+' | b' ' | b'#' | b'0') {
            match b[i] {
                b'0' => zero = true,
                b'-' => left = true,
                b'+' => plus = true,
                _ => {}
            }
            i += 1;
        }
        // width (literal or *)
        let mut width = 0usize;
        if i < b.len() && b[i] == b'*' {
            width = next(&mut ai) as i32 as isize as usize;
            i += 1;
        } else {
            while i < b.len() && b[i].is_ascii_digit() {
                width = width * 10 + (b[i] - b'0') as usize;
                i += 1;
            }
        }
        // precision
        let mut prec: Option<usize> = None;
        if i < b.len() && b[i] == b'.' {
            i += 1;
            if i < b.len() && b[i] == b'*' {
                prec = Some(next(&mut ai) as i32 as isize as usize);
                i += 1;
            } else {
                let mut p = 0usize;
                while i < b.len() && b[i].is_ascii_digit() {
                    p = p * 10 + (b[i] - b'0') as usize;
                    i += 1;
                }
                prec = Some(p);
            }
        }
        // length modifiers
        let mut wide = false;
        let mut long = false;
        while i < b.len() && matches!(b[i], b'h' | b'l' | b'z' | b'j' | b't' | b'L' | b'I') {
            if b[i] == b'l' {
                wide = true;
                long = true;
            }
            if b[i] == b'z' || b[i] == b'j' {
                long = true;
            }
            i += 1;
            // I32/I64 suffix digits
            while i < b.len() && b[i].is_ascii_digit() {
                i += 1;
            }
        }
        if i >= b.len() {
            break;
        }
        let conv = b[i] as char;
        i += 1;
        let raw = next(&mut ai);
        let piece: String = match conv {
            's' => {
                let s = if wide { read_wstr(raw) } else { read_str(raw) };
                match prec {
                    Some(p) => s.chars().take(p).collect(),
                    None => s,
                }
            }
            'c' => char::from_u32(raw as u32).unwrap_or('?').to_string(),
            'd' | 'i' => {
                let v = if long { raw as i64 } else { raw as i32 as i64 };
                if plus && v >= 0 {
                    format!("+{v}")
                } else {
                    format!("{v}")
                }
            }
            'u' => format!("{}", if long { raw } else { raw as u32 as u64 }),
            'x' => format!("{:x}", if long { raw } else { raw as u32 as u64 }),
            'X' => format!("{:X}", if long { raw } else { raw as u32 as u64 }),
            'o' => format!("{:o}", if long { raw } else { raw as u32 as u64 }),
            'p' => format!("{raw:#x}"),
            'f' | 'F' => format!("{:.*}", prec.unwrap_or(6), f64::from_bits(raw)),
            'e' => format!("{:.*e}", prec.unwrap_or(6), f64::from_bits(raw)),
            'E' => format!("{:.*E}", prec.unwrap_or(6), f64::from_bits(raw)),
            'g' | 'G' => {
                let v = f64::from_bits(raw);
                let s = format!("{:.*}", prec.unwrap_or(6), v);
                s.trim_end_matches('0').trim_end_matches('.').to_string()
            }
            _ => format!("%{conv}"),
        };
        // pad to width
        if piece.len() < width {
            let pad = width - piece.len();
            if left {
                out.push_str(&piece);
                out.extend(std::iter::repeat(' ').take(pad));
            } else if zero && matches!(conv, 'd' | 'i' | 'u' | 'x' | 'X' | 'o') {
                let (sign, rest) = if piece.starts_with('-') || piece.starts_with('+') {
                    piece.split_at(1)
                } else {
                    ("", piece.as_str())
                };
                out.push_str(sign);
                out.extend(std::iter::repeat('0').take(pad));
                out.push_str(rest);
            } else {
                out.extend(std::iter::repeat(' ').take(pad));
                out.push_str(&piece);
            }
        } else {
            out.push_str(&piece);
        }
    }
    out
}

#[cfg(test)]
mod printf_tests {
    use super::format_with_args;

    fn fmt(f: &str, args: &[u64]) -> String {
        format_with_args(f, args, &|p| format!("<str{p}>"), &|p| format!("<wstr{p}>"))
    }

    #[test]
    fn path_building_percent_s_c_s() {
        // The exact boot-path shape: sprintf("%s%c%s", dir, '\\', rel).
        let out = format_with_args(
            "%s%c%s",
            &[1, b'\\' as u64, 2],
            &|p| if p == 1 { "C:\\game".into() } else { "exec\\configuration.pcpath".into() },
            &|_| String::new(),
        );
        assert_eq!(out, "C:\\game\\exec\\configuration.pcpath");
    }

    #[test]
    fn bsearch_finds_and_misses() {
        // The unimplemented stub returned NULL for every lookup.
        let table = [3i64, 7, 11, 19, 42, 100];
        for (i, &v) in table.iter().enumerate() {
            assert_eq!(super::bsearch_index(table.len(), |m| (v > table[m]) as i64 - (v < table[m]) as i64), Some(i));
        }
        assert_eq!(super::bsearch_index(table.len(), |m| (8 > table[m]) as i64 - (8 < table[m]) as i64), None);
        assert_eq!(super::bsearch_index(0, |_| 0), None);
    }

    #[test]
    fn strpbrk_strspn_strcspn() {
        // Unimplemented stubs returned 0/NULL for every parse.
        assert_eq!(super::strpbrk_index(b"entityZone02", b"0123456789"), Some(10));
        assert_eq!(super::strpbrk_index(b"a/b\\c", b"/\\"), Some(1));
        assert_eq!(super::strpbrk_index(b"abc", b"xyz"), None);
        assert_eq!(super::strpbrk_index(b"", b"x"), None);
        assert_eq!(super::strspn_len(b"  \tabc", b" \t"), 3);
        assert_eq!(super::strspn_len(b"abc", b"xyz"), 0);
        assert_eq!(super::strcspn_len(b"zone;rest", b";,"), 4);
        assert_eq!(super::strcspn_len(b"zone", b";"), 4);
    }

    #[test]
    fn strtod_endptr_prefix() {
        // luaO_str2num: strtod(s,&end); fail if end==s or *end!=0.
        // Endptr was never written, so tonumber("0")/tonumber("15") in
        // banterzone's "0-15" requirement parse both came back nil.
        assert_eq!(super::parse_float_prefix(b"0"), (0.0, 1));
        assert_eq!(super::parse_float_prefix(b"15"), (15.0, 2));
        assert_eq!(super::parse_float_prefix(b"  -2.5e2x"), (-250.0, 8));
        assert_eq!(super::parse_float_prefix(b"abc"), (0.0, 0));
        assert_eq!(super::parse_float_prefix(b"0x10"), (16.0, 4));
        assert_eq!(super::parse_float_prefix(b".5"), (0.5, 2));
        assert_eq!(super::parse_int_prefix(b"0x1f;", 0), (31, 4));
        assert_eq!(super::parse_int_prefix(b"010", 0), (8, 3));
        assert_eq!(super::parse_int_prefix(b" -42abc", 10), (-42, 4));
        assert_eq!(super::parse_int_prefix(b"zz", 10), (0, 0));
    }

    #[test]
    fn guest_comparator_eax_sign() {
        // mov eax,-1 zero-extends: rax=0xffffffff must read as -1, not
        // +4294967295 (bsearch LUT lookups for usePlayer/useSon missed).
        assert_eq!(super::guest_cmp_result(0x0000_0000_ffff_ffff), -1);
        assert_eq!(super::guest_cmp_result(0), 0);
        assert_eq!(super::guest_cmp_result(1), 1);
        // bsearch driven by eax-style results finds every entry.
        let table = [3i64, 7, 11, 19, 42, 100];
        for (i, &v) in table.iter().enumerate() {
            let idx = super::bsearch_index(table.len(), |m| {
                let r = (v > table[m]) as i32 - (v < table[m]) as i32;
                super::guest_cmp_result(r as u32 as u64)
            });
            assert_eq!(idx, Some(i));
        }
    }

    #[test]
    fn numeric_conversions() {
        assert_eq!(fmt("%d %u %x %04d %-5d|", &[(-3i64) as u64, 7, 0xab, 42, 9]), "-3 7 ab 0042 9    |");
        assert_eq!(fmt("%.2f %s %%", &[1.5f64.to_bits(), 5]), "1.50 <str5> %");
        assert_eq!(fmt("%lld %zu", &[u64::MAX, 123]), "-1 123");
    }
}
