//! DXBC (Direct3D shader bytecode) reflection: a minimal `ID3D11ShaderReflection`
//! implementation in Rust so the port does not need DXVK to provide
//! `D3DReflect` (DXVK does not export it — see docs/DXVK_ANDROID.md).
//!
//! The game calls `D3DReflect(bytecode, size, IID_ID3D11ShaderReflection, &out)`
//! and then reads the input/output parameter descriptors to build input layouts
//! and validate shaders. We parse the DXBC container and its RDEF (reflection
//! data) chunk and expose the parts the game uses through a host thunk vtable.

/// Parsed shader description (the subset the game reads).
#[derive(Default, Clone)]
pub struct ShaderDesc {
    pub version: u32,
    pub input_parameters: Vec<ParamDesc>,
    pub output_parameters: Vec<ParamDesc>,
    pub bound_resources: Vec<ResourceDesc>,
}

#[derive(Default, Clone)]
pub struct ParamDesc {
    pub name: String,
    pub semantic: String,
    pub register: u32,
    pub mask: u8,
    pub rows: u32,
    pub cols: u32,
    pub kind: u32,
}

#[derive(Default, Clone)]
pub struct ResourceDesc {
    pub name: String,
    pub kind: u32,
    pub bind_point: u32,
    pub bind_count: u32,
    pub flags: u32,
    pub return_type: u32,
    pub dimension: u32,
    pub num_samples: u32,
}

fn u32le(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}

/// Parse a DXBC blob into a `ShaderDesc`. Returns None if it is not DXBC.
pub fn parse(blob: &[u8]) -> Option<ShaderDesc> {
    if blob.len() < 32 || &blob[0..4] != b"DXBC" {
        return None;
    }
    let chunk_count = u32le(blob, 28) as usize;
    if 32 + chunk_count * 4 > blob.len() {
        return None;
    }
    let mut desc = ShaderDesc::default();
    for i in 0..chunk_count {
        let off = u32le(blob, 32 + i * 4) as usize;
        if off + 8 > blob.len() {
            continue;
        }
        let fourcc = &blob[off..off + 4];
        let size = u32le(blob, off + 4) as usize;
        let chunk = &blob[off + 8..(off + 8 + size).min(blob.len())];
        match fourcc {
            b"RDEF" => {
                let d = parse_rdef(chunk);
                desc.version = d.version;
                desc.bound_resources = d.bound_resources;
            }
            b"ISGN" | b"ISG1" => desc.input_parameters = parse_signature(chunk),
            b"OSGN" | b"OSG1" | b"OSG5" => desc.output_parameters = parse_signature(chunk),
            _ => {}
        }
    }
    Some(desc)
}

fn cstr(d: &[u8], off: usize) -> String {
    if off >= d.len() { return String::new(); }
    let end = d[off..].iter().position(|&b| b == 0).map(|p| off + p).unwrap_or(d.len());
    String::from_utf8_lossy(&d[off..end]).into_owned()
}

/// RDEF layout: header {cb_count, cb_offset, rb_count, rb_offset,
/// version/program-type, flags, creator_offset}; resource binding desc
/// is 32 bytes {name_off, type, return_type, dimension, num_samples,
/// bind_point, bind_count, flags}. The old parser read cb_count at +28
/// and walked made-up strides, so BoundResources came back empty/garbage
/// and the guest never populated its SRV/UAV descriptor tables.
fn parse_rdef(d: &[u8]) -> ShaderDesc {
    let mut desc = ShaderDesc::default();
    if d.len() < 28 {
        return desc;
    }
    let rb_count = u32le(d, 8) as usize;
    let rb_off = u32le(d, 12) as usize;
    desc.version = u32le(d, 16);
    for i in 0..rb_count.min(256) {
        let p = rb_off + i * 32;
        if p + 32 > d.len() { break; }
        desc.bound_resources.push(ResourceDesc {
            name: cstr(d, u32le(d, p) as usize),
            kind: u32le(d, p + 4),
            return_type: u32le(d, p + 8),
            dimension: u32le(d, p + 12),
            num_samples: u32le(d, p + 16),
            bind_point: u32le(d, p + 20),
            bind_count: u32le(d, p + 24),
            flags: u32le(d, p + 28),
        });
    }
    desc
}

/// ISGN/OSGN: {count, offset} then 24-byte elements {name_off,
/// semantic_index, system_value, component_type, register, mask,
/// read_write_mask, stream, min_precision}.
fn parse_signature(d: &[u8]) -> Vec<ParamDesc> {
    let mut out = Vec::new();
    if d.len() < 8 { return out; }
    let count = u32le(d, 0) as usize;
    let base = u32le(d, 4) as usize;
    for i in 0..count.min(64) {
        let p = base + i * 24;
        if p + 24 > d.len() { break; }
        out.push(ParamDesc {
            name: cstr(d, u32le(d, p) as usize),
            semantic: cstr(d, u32le(d, p) as usize),
            register: u32le(d, p + 16),
            mask: d[p + 20],
            rows: 1,
            cols: 4,
            kind: u32le(d, p + 12),
        });
    }
    out
}

/// IID_ID3D11ShaderReflection, used to validate the requested interface.
pub const IID_ID3D11_SHADER_REFLECTION: [u8; 16] =
    [0x0a, 0x21, 0x11, 0x8d, 0xf2, 0x0a, 0x9d, 0x4d, 0x9d, 0x86, 0x16, 0xe3, 0xf9, 0x90, 0x6f, 0x4e];

/// A reflection object the guest can hold. `make_object` builds a thunk vtable
/// exposing the methods the game calls and returns its pointer.
pub fn make_object(desc: ShaderDesc) -> u64 {
    use crate::hostcall;
    use std::sync::{Arc, Mutex};

    let state = Arc::new(Mutex::new(desc));

    // ID3D11ShaderReflection vtable (indices):
    // 0 QueryInterface,1 AddRef,2 Release,3 GetDesc,
    // 4 GetConstantBufferByIndex,5 GetConstantBufferByName,
    // 6 GetResourceBindingDesc,7 GetInputParameterDesc,
    // 8 GetOutputParameterDesc, ...
    const VT_LEN: usize = 30;
    let s1 = state.clone();
    let get_input = hostcall::register(move |cpu| unsafe {
        let c = &mut *cpu;
        // (this, index, D3D11_SIGNATURE_PARAMETER_DESC*)
        let idx = c.gpr.rdx as usize;
        let out = c.gpr.r8;
        let d = s1.lock().unwrap();
        if let Some(p) = d.input_parameters.get(idx) {
            write_sig_desc(out, p);
            c.gpr.rax = 0;
        } else {
            c.gpr.rax = 0x8007_0002; // E_INVALIDARG
        }
    });
    let s2 = state.clone();
    let get_output = hostcall::register(move |cpu| unsafe {
        let c = &mut *cpu;
        let idx = c.gpr.rdx as usize;
        let out = c.gpr.r8;
        let d = s2.lock().unwrap();
        if let Some(p) = d.output_parameters.get(idx) {
            write_sig_desc(out, p);
            c.gpr.rax = 0;
        } else {
            c.gpr.rax = 0x8007_0002;
        }
    });
    let s3 = state.clone();
    let get_bind = hostcall::register(move |cpu| unsafe {
        let c = &mut *cpu;
        let idx = c.gpr.rdx as usize;
        let out = c.gpr.r8;
        let d = s3.lock().unwrap();
        if let Some(r) = d.bound_resources.get(idx) {
            // D3D11_SHADER_INPUT_BIND_DESC { LPCSTR Name; D3D_SIT Type; UINT BindPoint;
            //   UINT BindCount; UINT Flags; D3D_RESOURCE_RETURN_TYPE ReturnType;
            //   D3D_SRV_DIMENSION Dimension; UINT NumSamples; }
            if out != 0 {
                // Stable NUL-terminated name (leaked; reflection objects
                // live for the process in practice).
                let name = Box::leak(format!("{}\0", r.name).into_boxed_str());
                *(out as *mut u64) = name.as_ptr() as u64;
                *((out as *mut u8).add(8) as *mut u32) = r.kind;
                *((out as *mut u8).add(12) as *mut u32) = r.bind_point;
                *((out as *mut u8).add(16) as *mut u32) = r.bind_count.max(1);
                *((out as *mut u8).add(20) as *mut u32) = r.flags;
                *((out as *mut u8).add(24) as *mut u32) = r.return_type;
                *((out as *mut u8).add(28) as *mut u32) = r.dimension;
                *((out as *mut u8).add(32) as *mut u32) = r.num_samples;
            }
            c.gpr.rax = 0;
        } else {
            c.gpr.rax = 0x8007_0002;
        }
    });
    let query = hostcall::register(|cpu| unsafe { (*cpu).gpr.rax = 0; });
    let s4 = state.clone();
    let get_desc = hostcall::register(move |cpu| unsafe {
        let c = &mut *cpu;
        // D3D11_SHADER_DESC: u32 Version; LPCSTR Creator; u32 Flags;
        // u32 ConstantBuffers; u32 BoundResources; u32 InputParameters;
        // u32 OutputParameters; u32 InstructionCount; ...
        let out = c.gpr.rdx;
        if out != 0 {
            let d = s4.lock().unwrap();
            std::ptr::write_bytes(out as *mut u8, 0, 56);
            // D3D11_SHADER_DESC: Version@0, Creator@8, Flags@16,
            // ConstantBuffers@20, BoundResources@24, InputParameters@28,
            // OutputParameters@32, InstructionCount@36, ...
            *(out as *mut u32) = d.version;
            *((out as *mut u8).add(20) as *mut u32) =
                d.bound_resources.iter().filter(|r| r.kind == 0).count() as u32;
            *((out as *mut u8).add(24) as *mut u32) = d.bound_resources.len() as u32;
            *((out as *mut u8).add(28) as *mut u32) = d.input_parameters.len() as u32;
            *((out as *mut u8).add(32) as *mut u32) = d.output_parameters.len() as u32;
        }
        c.gpr.rax = 0;
    });

    hostcall::make_com_object(hostcall::build_vtable(&[
        (0, query),
        (1, query),
        (2, query),
        (3, get_desc),
        (7, get_input),
        (8, get_output),
        (6, get_bind),
    ], VT_LEN))
}

unsafe fn write_sig_desc(out: u64, p: &ParamDesc) {
    if out == 0 { return; }
    // D3D11_SIGNATURE_PARAMETER_DESC (56 bytes on x64):
    // 0 LPCSTR SemanticName; 8 UINT SemanticIndex; 12 UINT Register;
    // 16 BYTE SystemValueType; 20 D3D_REGISTER_COMPONENT_TYPE ComponentType;
    // 24 BYTE Mask; 25 BYTE ReadWriteMask; 28 UINT Stream; 32 UINT MinPrecision;
    // 36 UINT Rows; 40 UINT Columns; ...
    *(out as *mut u64) = p.semantic.as_ptr() as u64;
    *((out as *mut u8).add(8) as *mut u32) = 0;
    *((out as *mut u8).add(12) as *mut u32) = p.register;
    *((out as *mut u8).add(16) as *mut u8) = 0;
    *((out as *mut u8).add(20) as *mut u32) = 3; // FLOAT
    *((out as *mut u8).add(24) as *mut u8) = p.mask;
    *((out as *mut u8).add(25) as *mut u8) = p.mask;
    *((out as *mut u8).add(28) as *mut u32) = 0;
    *((out as *mut u8).add(36) as *mut u32) = p.rows.max(1);
    *((out as *mut u8).add(40) as *mut u32) = p.cols.max(1);
}

#[cfg(test)]
mod tests {
    #[test]
    fn rdef_bound_resources_parse() {
        // RDEF: cb_count=1 cb_off=28 rb_count=2 rb_off=60, bindings at 60/92,
        // names at 124/132. Old parser read cb_count at +28 (the first
        // binding's name offset) and returned garbage/empty bindings.
        let mut rdef = vec![0u8; 160];
        let put = |b: &mut [u8], o: usize, v: u32| b[o..o + 4].copy_from_slice(&v.to_le_bytes());
        put(&mut rdef, 0, 1); put(&mut rdef, 4, 28);
        put(&mut rdef, 8, 2); put(&mut rdef, 12, 60);
        // binding 0: texture t2
        put(&mut rdef, 60, 124); put(&mut rdef, 64, 2); put(&mut rdef, 80, 2); put(&mut rdef, 84, 1);
        // binding 1: structured buffer t17 stride 104 in num_samples
        put(&mut rdef, 92, 132); put(&mut rdef, 96, 7); put(&mut rdef, 108, 104);
        put(&mut rdef, 112, 17); put(&mut rdef, 116, 1);
        rdef[124..131].copy_from_slice(b"gTex\0\0\0");
        rdef[132..140].copy_from_slice(b"gWorld\0\0");
        let mut dxbc = Vec::new();
        dxbc.extend_from_slice(b"DXBC");
        dxbc.extend_from_slice(&[0u8; 20]);
        dxbc.extend_from_slice(&(36 + 8 + rdef.len() as u32).to_le_bytes());
        dxbc.extend_from_slice(&1u32.to_le_bytes());
        dxbc.extend_from_slice(&36u32.to_le_bytes());
        dxbc.extend_from_slice(b"RDEF");
        dxbc.extend_from_slice(&(rdef.len() as u32).to_le_bytes());
        dxbc.extend_from_slice(&rdef);
        let d = super::parse(&dxbc).expect("parse");
        assert_eq!(d.bound_resources.len(), 2);
        assert_eq!(d.bound_resources[0].name, "gTex");
        assert_eq!(d.bound_resources[0].bind_point, 2);
        assert_eq!(d.bound_resources[1].name, "gWorld");
        assert_eq!(d.bound_resources[1].bind_point, 17);
        assert_eq!(d.bound_resources[1].num_samples, 104);
    }
}
