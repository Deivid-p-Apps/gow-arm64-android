//! CPU interpreter for DXBC (SM5) compute shaders, own implementation.
//!
//! The native backend keeps every buffer's backing bytes on the CPU
//! (`resource_data`), so executing the guest's culling/transform compute
//! shaders here writes the instance buffer and indirect-args buffer the
//! draws then read — no SPIR-V translation or GPU readback needed for
//! correctness. DXVK served only as an encoding oracle (opcode/operand
//! layout facts); this code is written from the DXBC format itself.
//!
//! Unsupported opcodes abort the whole dispatch before any thread runs
//! (pre-validated), so a shader we cannot execute leaves state untouched
//! instead of half-written.

use std::collections::HashMap;

#[derive(Clone, Debug)]
struct Index {
    imm: i64,
    rel: Option<Box<Operand>>,
}

#[derive(Clone, Debug)]
struct Operand {
    reg: u32,
    /// 0 = mask (dst), 1 = swizzle (src), 2 = select1; bits as encoded.
    sel_mode: u32,
    sel: u32,
    ncomp: u32,
    indices: Vec<Index>,
    neg: bool,
    abs: bool,
    imm: [u32; 4],
}

#[derive(Clone, Debug)]
struct Instr {
    op: u32,
    token: u32,
    ops: Vec<Operand>,
    /// Bare immediates (dcl_*), in encoding order.
    imms: Vec<u32>,
}

impl Program {
    pub fn instr_count(&self) -> usize { self.instrs.len() }
    pub fn ops(&self) -> Vec<u32> { self.instrs.iter().map(|i| i.op).collect() }
}
pub struct Program {
    instrs: Vec<Instr>,
    thread_group: [u32; 3],
    temps: usize,
    /// t/u/g slot -> structured stride (0 = raw/typed).
    strides: HashMap<(u32, u32), usize>,
    tgsm_sizes: HashMap<u32, usize>,
    icb: Vec<[u32; 4]>,
    indexable: HashMap<u32, usize>,
    /// UAV slots declared structured/raw (buffer writes: culling,
    /// instance transform, indirect args). Typed-UAV-only shaders are
    /// post/lighting passes whose output the diagnostic path never reads.
    pub uav_buffer_slots: std::collections::HashSet<u32>,
    match_end: Vec<usize>,
    else_at: Vec<usize>,
}

/// Operand layout per opcode: (operands, bare immediates).
fn layout(op: u32) -> Option<(usize, usize)> {
    Some(match op {
        // dcl
        88 => (1, 1), 89 => (1, 0), 90 => (1, 0), 91 => (1, 1),
        95 | 98 | 101 => (1, 0),
        96 | 97 | 99 | 100 | 102 | 103 => (1, 1),
        104 => (0, 1), 105 => (0, 3), 106 => (0, 0),
        143 => (1, 0), 155 => (0, 3),
        156 => (1, 1), 157 => (1, 0), 158 => (1, 1),
        159 => (1, 1), 160 => (1, 2), 161 => (1, 0), 162 => (1, 1),
        // no operands
        2 | 7 | 10 | 18 | 21 | 22 | 23 | 48 | 58 | 62 | 190 | 207 => (0, 0),
        // one src
        3 | 6 | 8 | 13 | 31 | 63 | 76 => (1, 0),
        4 | 44 => (1, 0), 5 => (2, 0),
        // dst, src
        25 | 26 | 27 | 28 | 40 | 43 | 47 | 54 | 59 | 64 | 65 | 66 | 67
        | 68 | 75 | 86 | 129 | 130 | 131 | 134 | 135 | 136 | 137 | 141
        | 199 | 201 | 202 | 212 | 214 | 215 | 216 | 217 => (2, 0),
        77 => (3, 0), // sincos dst,dst,src
        // dst, src, src
        0 | 1 | 14 | 15 | 16 | 17 | 24 | 29 | 30 | 32 | 33 | 34 | 36 | 37
        | 39 | 41 | 42 | 49 | 51 | 52 | 56 | 57 | 60 | 79 | 80 | 83 | 84
        | 85 | 87 | 191 | 192 | 193 | 194 | 195 | 196 | 197 | 198 | 210 => (3, 0),
        // dst, dst, src, src
        38 | 78 | 81 | 132 | 133 => (4, 0),
        // dst, src, src, src
        35 | 50 | 55 | 82 | 138 | 139 | 200 | 211 => (4, 0),
        140 | 213 => (5, 0), 142 => (5, 0),
        // memory
        45 => (3, 0), 46 => (4, 0), 61 => (3, 0), 108 => (4, 0),
        109 => (4, 0), 110 => (3, 0), 111 => (2, 0), 121 => (2, 0),
        69 => (4, 0), 70 | 71 | 72 | 74 | 126 => (5, 0), 73 => (6, 0),
        127 => (5, 0), 128 => (6, 0),
        163 | 165 | 167 => (3 + (op == 167) as usize, 0),
        164 | 166 => (3, 0), 168 => (4, 0),
        169 | 170 | 171 | 173 | 174 | 175 | 176 | 177 => (3, 0),
        172 => (4, 0),
        178 | 179 => (2, 0),
        180 | 181 | 182 | 183 | 184 | 186 | 187 | 188 | 189 => (4, 0),
        185 => (5, 0),
        _ => return None,
    })
}

/// Opcodes this interpreter actually executes (pre-validation set).
fn supported(op: u32) -> bool {
    matches!(op,
        0|1|2|3|6|7|8|10|14|15|16|17|18|21|22|23|24|25|26|27|28|29|30|
        31|32|33|34|35|36|37|38|39|40|41|42|43|47|48|49|50|51|52|53|54|
        45|46|55|56|57|58|59|60|61|62|71|72|63|64|65|66|67|68|75|76|77|78|79|80|81|
        82|83|84|85|86|87|88|89|90|95|96|97|98|99|100|101|102|103|104|
        105|106|109|121|127|129|130|131|132|133|134|135|136|137|138|139|140|141|
        142|155|156|157|158|159|160|161|162|163|164|165|166|167|168|169|
        170|171|172|173|174|175|176|177|178|179|180|181|182|183|184|185|
        186|187|188|189|190)
}

fn decode_operand(toks: &[u32], mut i: usize) -> Option<(Operand, usize)> {
    let t = *toks.get(i)?;
    i += 1;
    let ncomp = t & 3;
    let sel_mode = (t >> 2) & 3;
    let sel = (t >> 4) & 0xff;
    let reg = (t >> 12) & 0xff;
    let idxdim = (t >> 20) & 3;
    let (mut neg, mut abs) = (false, false);
    let mut ext = t >> 31 != 0;
    while ext {
        let e = *toks.get(i)?;
        i += 1;
        if e & 0x3f == 1 {
            neg = e >> 6 & 1 != 0;
            abs = e >> 7 & 1 != 0;
        }
        ext = e >> 31 != 0;
    }
    let mut imm = [0u32; 4];
    if reg == 4 || reg == 5 {
        let n = match (reg, ncomp) {
            (4, 1) => 1, (4, _) => 4, (5, 1) => 2, _ => 8,
        };
        for k in 0..n.min(4) {
            imm[k] = *toks.get(i + k)?;
        }
        return Some((Operand { reg, sel_mode, sel, ncomp, indices: vec![],
                               neg, abs, imm }, i + n));
    }
    let mut indices = Vec::new();
    for d in 0..idxdim {
        let rep = (t >> (22 + 3 * d)) & 7;
        let (mut v, rel) = match rep {
            0 => (*toks.get(i)? as i32 as i64, None),
            1 => ((*toks.get(i)? as i64) | ((*toks.get(i + 1)? as i64) << 32), None),
            2 => (0, Some(Box::new(decode_operand(toks, i).map(|(o, ni)| { i = ni; o })?))),
            3 => (*toks.get(i)? as i32 as i64,
                  Some(Box::new(decode_operand(toks, i + 1).map(|(o, ni)| { i = ni - 1; o })?))),
            4 => ((*toks.get(i)? as i64) | ((*toks.get(i + 1)? as i64) << 32),
                  Some(Box::new(decode_operand(toks, i + 2).map(|(o, ni)| { i = ni - 2; o })?))),
            _ => return None,
        };
        i += match rep { 0 => 1, 1 => 2, 2 => 0, 3 => 1, 4 => 2, _ => 0 };
        if rep == 2 { v = 0; }
        indices.push(Index { imm: v, rel });
    }
    Some((Operand { reg, sel_mode, sel, ncomp, indices, neg, abs, imm }, i))
}

pub fn decode(dxbc: &[u8]) -> Result<Program, String> {
    if dxbc.len() < 32 || &dxbc[..4] != b"DXBC" {
        return Err("not dxbc".into());
    }
    let rd = |o: usize| u32::from_le_bytes(dxbc[o..o + 4].try_into().unwrap());
    let mut shex = None;
    for c in 0..rd(28) as usize {
        let o = rd(32 + 4 * c) as usize;
        if o + 8 > dxbc.len() { continue; }
        let size = rd(o + 4) as usize;
        if &dxbc[o..o + 4] == b"SHEX" || &dxbc[o..o + 4] == b"SHDR" {
            shex = Some(&dxbc[o + 8..(o + 8 + size).min(dxbc.len())]);
        }
    }
    let shex = shex.ok_or("no shex")?;
    let toks: Vec<u32> = shex.chunks_exact(4)
        .map(|c| u32::from_le_bytes(c.try_into().unwrap())).collect();
    if toks.len() < 2 { return Err("short shex".into()); }
    let length = (toks[1] as usize).min(toks.len());
    let mut prog = Program {
        instrs: Vec::new(), thread_group: [1, 1, 1], temps: 0,
        strides: HashMap::new(), tgsm_sizes: HashMap::new(),
        icb: Vec::new(), indexable: HashMap::new(), uav_buffer_slots: Default::default(),
        match_end: Vec::new(), else_at: Vec::new(),
    };
    let mut i = 2usize;
    while i < length {
        let t = toks[i];
        let op = t & 0x7ff;
        if op == 53 {
            // custom_data: 2nd dword is total length.
            let ln = *toks.get(i + 1).ok_or("custom_data len")? as usize;
            if ln < 2 || i + ln > toks.len() { return Err("custom_data range".into()); }
            if (t >> 11) == 3 {
                for v in toks[i + 2..i + ln].chunks_exact(4) {
                    prog.icb.push([v[0], v[1], v[2], v[3]]);
                }
            }
            prog.instrs.push(Instr { op, token: t, ops: vec![], imms: vec![] });
            i += ln;
            continue;
        }
        let ln = ((t >> 24) & 0x7f) as usize;
        if ln == 0 || i + ln > toks.len() {
            return Err(format!("bad instr len op={op} at {i}"));
        }
        let body = &toks[i..i + ln];
        let (nops, nimms) = layout(op).ok_or_else(|| format!("unknown opcode {op}"))?;
        if !supported(op) {
            return Err(format!("unsupported opcode {op}"));
        }
        let mut j = 1usize;
        if t >> 31 != 0 {
            while j < body.len() {
                let e = body[j];
                j += 1;
                if e >> 31 == 0 { break; }
            }
        }
        let mut ops = Vec::new();
        for _ in 0..nops {
            let (o, nj) = decode_operand(body, j)
                .ok_or_else(|| format!("operand decode op={op}"))?;
            ops.push(o);
            j = nj;
        }
        let mut imms = Vec::new();
        for _ in 0..nimms {
            imms.push(*body.get(j).ok_or("dcl imm")?);
            j += 1;
        }
        match op {
            104 => prog.temps = imms[0] as usize,
            105 => { prog.indexable.insert(imms[0], imms[1] as usize); }
            155 => prog.thread_group = [imms[0].max(1), imms[1].max(1), imms[2].max(1)],
            157 => {
                if let Some(o) = ops.first() {
                    if let Some(ix) = o.indices.first() {
                        prog.uav_buffer_slots.insert(ix.imm as u32);
                    }
                }
            }
            158 | 162 => {
                if op == 158 {
                    if let Some(o) = ops.first() {
                        if let Some(ix) = o.indices.first() {
                            prog.uav_buffer_slots.insert(ix.imm as u32);
                        }
                    }
                }
                if let Some(o) = ops.first() {
                    if let Some(ix) = o.indices.first() {
                        prog.strides.insert((o.reg, ix.imm as u32), imms[0] as usize);
                    }
                }
            }
            159 => {
                if let Some(o) = ops.first() {
                    if let Some(ix) = o.indices.first() {
                        prog.tgsm_sizes.insert(ix.imm as u32, imms[0] as usize);
                    }
                }
            }
            160 => {
                if let Some(o) = ops.first() {
                    if let Some(ix) = o.indices.first() {
                        prog.tgsm_sizes.insert(ix.imm as u32,
                            imms[0] as usize * imms[1] as usize);
                        prog.strides.insert((31, ix.imm as u32), imms[0] as usize);
                    }
                }
            }
            _ => {}
        }
        prog.instrs.push(Instr { op, token: t, ops, imms });
        i += ln;
    }
    {
        let n = prog.instrs.len();
        prog.match_end = vec![usize::MAX; n];
        prog.else_at = vec![usize::MAX; n];
        let mut stack: Vec<usize> = Vec::new();
        for (pc, ins) in prog.instrs.iter().enumerate() {
            match ins.op {
                31 | 48 | 76 => stack.push(pc),
                18 => { if let Some(&s) = stack.last() { prog.else_at[s] = pc; } }
                21 | 22 | 23 => {
                    if let Some(s) = stack.pop() {
                        prog.match_end[s] = pc;
                        prog.match_end[pc] = s;
                        if prog.else_at[s] != usize::MAX {
                            let e = prog.else_at[s];
                            prog.match_end[e] = pc;
                        }
                    }
                }
                _ => {}
            }
        }
    }
    Ok(prog)
}

/// Bindings resolved to resource ids in the caller's backing map.
pub struct Bindings {
    pub srvs: Vec<u64>,
    pub uavs: Vec<u64>,
    pub cbs: Vec<u64>,
    /// resource id -> (width, height, dxgi format) for textures.
    pub tex: HashMap<u64, (u32, u32, u32)>,
    /// DXGI format per SRV slot (view desc), 0 = unknown.
    pub srv_fmt: Vec<u32>,
    pub uav_fmt: Vec<u32>,
    /// Cloned CB bytes per slot (hot path: no map lookup per read).
    pub cb_data: Vec<Vec<u8>>,
}

fn read_u32(data: &[u8], off: usize) -> u32 {
    if off + 4 <= data.len() {
        u32::from_le_bytes(data[off..off + 4].try_into().unwrap())
    } else { 0 }
}
fn write_u32(data: &mut [u8], off: usize, v: u32) {
    if off + 4 <= data.len() {
        data[off..off + 4].copy_from_slice(&v.to_le_bytes());
    }
}

struct Thread<'a> {
    prog: &'a Program,
    temps: Vec<[u32; 4]>,
    indexable: HashMap<u32, Vec<[u32; 4]>>,
    tid: [u32; 3],
    gid: [u32; 3],
    local: [u32; 3],
}

impl Thread<'_> {
    fn index(&self, ix: &Index, data: &HashMap<u64, Vec<u8>>,
             bind: &Bindings) -> i64 {
        let mut v = ix.imm;
        if let Some(rel) = &ix.rel {
            v += self.read(rel, data, bind)[0] as i32 as i64;
        }
        v
    }

    fn read(&self, o: &Operand, data: &HashMap<u64, Vec<u8>>,
            bind: &Bindings) -> [u32; 4] {
        let raw: [u32; 4] = match o.reg {
            0 => {
                let n = o.indices.first().map(|x| self.index(x, data, bind)).unwrap_or(0);
                self.temps.get(n as usize).copied().unwrap_or([0; 4])
            }
            3 => {
                let a = o.indices.first().map(|x| self.index(x, data, bind)).unwrap_or(0);
                let n = o.indices.get(1).map(|x| self.index(x, data, bind)).unwrap_or(0);
                self.indexable.get(&(a as u32))
                    .and_then(|v| v.get(n as usize)).copied().unwrap_or([0; 4])
            }
            4 | 5 => o.imm,
            8 => {
                let slot = o.indices.first().map(|x| self.index(x, data, bind)).unwrap_or(0);
                let vec = o.indices.get(1).map(|x| self.index(x, data, bind)).unwrap_or(0);
                match bind.cb_data.get(slot as usize) {
                    Some(d) if !d.is_empty() => std::array::from_fn(|k|
                        read_u32(d, (vec as usize) * 16 + k * 4)),
                    _ => {
                        let id = bind.cbs.get(slot as usize).copied().unwrap_or(0);
                        match data.get(&id) {
                            Some(d) => std::array::from_fn(|k|
                                read_u32(d, (vec as usize) * 16 + k * 4)),
                            None => [0; 4],
                        }
                    }
                }
            }
            9 => {
                let vec = o.indices.first().map(|x| self.index(x, data, bind)).unwrap_or(0);
                self.prog.icb.get(vec as usize).copied().unwrap_or([0; 4])
            }
            13 => [0; 4],
            32 => [self.tid[0], self.tid[1], self.tid[2], 0],
            33 => [self.gid[0], self.gid[1], self.gid[2], 0],
            34 => [self.local[0], self.local[1], self.local[2], 0],
            36 => {
                let tg = self.prog.thread_group;
                [self.local[0] + tg[0] * (self.local[1] + tg[1] * self.local[2]), 0, 0, 0]
            }
            _ => [0; 4],
        };
        let mut out = [0u32; 4];
        for k in 0..4 {
            out[k] = match (o.ncomp, o.sel_mode) {
                (1, _) => raw[0],
                (2, 1) => raw[((o.sel >> (2 * k)) & 3) as usize],
                (2, 2) => raw[(o.sel & 3) as usize],
                _ => raw[k],
            };
            if o.abs {
                out[k] = f32::from_bits(out[k]).abs().to_bits();
            }
            if o.neg {
                out[k] = (-f32::from_bits(out[k])).to_bits();
            }
        }
        out
    }

    fn write(&mut self, o: &Operand, val: [u32; 4],
             data: &HashMap<u64, Vec<u8>>, bind: &Bindings) {
        let mask = if o.ncomp == 1 { 1 } else if o.sel_mode == 2 {
            1 << (o.sel & 3)
        } else { o.sel & 0xf };
        let apply = |dst: &mut [u32; 4]| {
            for k in 0..4 {
                if mask >> k & 1 != 0 { dst[k] = val[k]; }
            }
        };
        match o.reg {
            0 => {
                let n = o.indices.first().map(|x| self.index(x, data, bind)).unwrap_or(0);
                if (n as usize) >= self.temps.len() {
                    self.temps.resize(n as usize + 1, [0; 4]);
                }
                apply(&mut self.temps[n as usize]);
            }
            3 => {
                let a = o.indices.first().map(|x| self.index(x, data, bind)).unwrap_or(0) as u32;
                let n = o.indices.get(1).map(|x| self.index(x, data, bind)).unwrap_or(0) as usize;
                let arr = self.indexable.entry(a).or_default();
                if n >= arr.len() { arr.resize(n + 1, [0; 4]); }
                apply(&mut arr[n]);
            }
            _ => {}
        }
    }
}

fn f(v: u32) -> f32 { f32::from_bits(v) }
fn f16_to_f32(h: u16) -> f32 {
    let sign = ((h >> 15) & 1) as u32;
    let exp = ((h >> 10) & 0x1f) as i32;
    let frac = (h & 0x3ff) as u32;
    let bits = if exp == 0 {
        if frac == 0 { sign << 31 }
        else { // subnormal: normalize
            let mut e = -14i32; let mut fr = frac;
            while fr & 0x400 == 0 { fr <<= 1; e -= 1; }
            (sign << 31) | (((e + 127) as u32) << 23) | ((fr & 0x3ff) << 13)
        }
    } else if exp == 31 {
        (sign << 31) | (0xff << 23) | (frac << 13)
    } else {
        (sign << 31) | (((exp - 15 + 127) as u32) << 23) | (frac << 13)
    };
    f32::from_bits(bits)
}
fn f32_to_f16(v: f32) -> u16 {
    let x = v.to_bits();
    let sign = ((x >> 16) & 0x8000) as u16;
    let exp = ((x >> 23) & 0xff) as i32 - 127 + 15;
    let frac = x & 0x7fffff;
    if exp >= 31 { return sign | 0x7c00 | if frac != 0 { 0x200 } else { 0 }; }
    if exp <= 0 {
        if exp < -10 { return sign; }
        let m = frac | 0x800000;
        let sh = (14 - exp) as u32;
        let mut h = (m >> sh) as u16;
        if m >> (sh - 1) & 1 != 0 && (h & 1 != 0 || m & ((1 << (sh - 1)) - 1) != 0) { h += 1; }
        return sign | h;
    }
    let mut h = sign | ((exp as u16) << 10) | (frac >> 13) as u16;
    if frac & 0x1000 != 0 && (h & 1 != 0 || frac & 0xfff != 0) { h += 1; }
    h
}
fn b(v: f32) -> u32 { v.to_bits() }
fn sat(token: u32, v: f32) -> f32 {
    if token >> 13 & 1 != 0 { v.clamp(0.0, 1.0) } else { v }
}

/// Execute one dispatch. `data` is the backing store keyed by resource id;
/// `counters` persists UAV alloc/consume counters by resource id.
/// Returns (threads run, steps) or an error string.
pub fn dispatch(prog: &Program, groups: [u32; 3], bind: &Bindings,
                data: &mut HashMap<u64, Vec<u8>>,
                counters: &mut HashMap<u64, u32>) -> Result<(u64, u64), String> {
    let tg = prog.thread_group;
    let total = (groups[0] as u64).checked_mul(groups[1] as u64)
        .and_then(|v| v.checked_mul(groups[2] as u64))
        .and_then(|v| v.checked_mul(tg[0] as u64 * tg[1] as u64 * tg[2] as u64))
        .unwrap_or(u64::MAX);
    if total > 4_000_000 {
        return Err(format!("dispatch too large: {total} threads"));
    }
    let (match_end, else_at) = (&prog.match_end, &prog.else_at);
    let mut steps_total = 0u64;
    for gz in 0..groups[2] { for gy in 0..groups[1] { for gx in 0..groups[0] {
        let mut tgsm: HashMap<u32, Vec<u8>> = prog.tgsm_sizes.iter()
            .map(|(&k, &sz)| (k, vec![0u8; sz])).collect();
        let mut temps_buf = vec![[0u32; 4]; prog.temps.max(1)];
        let mut indexable_buf: HashMap<u32, Vec<[u32; 4]>> = prog.indexable.iter()
            .map(|(&k, &len)| (k, vec![[0; 4]; len])).collect();
        for lz in 0..tg[2] { for ly in 0..tg[1] { for lx in 0..tg[0] {
            for t in temps_buf.iter_mut() { *t = [0; 4]; }
            for v in indexable_buf.values_mut() { for t in v.iter_mut() { *t = [0; 4]; } }
            let mut th = Thread {
                prog,
                temps: std::mem::take(&mut temps_buf),
                indexable: std::mem::take(&mut indexable_buf),
                tid: [gx * tg[0] + lx, gy * tg[1] + ly, gz * tg[2] + lz],
                gid: [gx, gy, gz],
                local: [lx, ly, lz],
            };
            let r = run_thread(&mut th, bind, data, counters,
                               &mut tgsm, match_end, else_at);
            temps_buf = th.temps;
            indexable_buf = th.indexable;
            steps_total += r?;
        }}}
    }}}
    Ok((total, steps_total))
}

fn resource_id(o: &Operand, bind: &Bindings) -> u64 {
    let slot = o.indices.first().map(|x| x.imm).unwrap_or(0) as usize;
    match o.reg {
        7 => bind.srvs.get(slot).copied().unwrap_or(0),
        30 => bind.uavs.get(slot).copied().unwrap_or(0),
        _ => 0,
    }
}

/// Byte address for ld/store/atomics on a resource operand.
/// Structured: index*stride + byteOffset. Raw/typed: byteOffset/coord.
fn addr(prog: &Program, res: &Operand, a: [u32; 4], b: Option<[u32; 4]>) -> usize {
    let slot = res.indices.first().map(|x| x.imm).unwrap_or(0) as u32;
    let stride = prog.strides.get(&(res.reg, slot)).copied().unwrap_or(0);
    if stride > 0 {
        a[0] as usize * stride + b.map(|v| v[0] as usize).unwrap_or(0)
    } else {
        a[0] as usize
    }
}

fn run_thread(th: &mut Thread, bind: &Bindings,
              data: &mut HashMap<u64, Vec<u8>>,
              counters: &mut HashMap<u64, u32>,
              tgsm: &mut HashMap<u32, Vec<u8>>,
              match_end: &[usize], else_at: &[usize]) -> Result<u64, String> {
    let prog = th.prog;
    let mut pc = 0usize;
    let mut steps = 0u64;
    // Control stack: (kind, start_pc) kind: 48 loop, 31 if, 76 switch.
    let mut ctrl: Vec<(u32, usize)> = Vec::new();
    let mut switch_val = 0u32;
    let mut switch_matched = false;
    while pc < prog.instrs.len() {
        steps += 1;
        static CAP: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
        if steps > *CAP.get_or_init(|| std::env::var("GOW_CS_STEP_CAP").ok()
                .and_then(|v| v.parse().ok()).unwrap_or(2_000_000)) {
            return Err(format!("step cap pc={pc} op={} tid={:?}", prog.instrs[pc].op, th.tid));
        }
        let ins = &prog.instrs[pc];
        let op = ins.op;
        static TRACE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if *TRACE.get_or_init(|| std::env::var("GOW_CS_TRACE").is_ok()) && steps < 200 {
            eprintln!("pc={pc} op={op} ctrl={ctrl:?}");
        }
        let src = |th: &Thread, i: usize, data: &HashMap<u64, Vec<u8>>| {
            th.read(&ins.ops[i], data, bind)
        };
        macro_rules! dst_write {
            ($i:expr, $v:expr) => {{
                let o = ins.ops[$i].clone();
                th.write(&o, $v, data, bind);
            }};
        }
        match op {
            53 | 58 | 88 | 89 | 90 | 95 | 96 | 97 | 98 | 99 | 100 | 101
            | 102 | 103 | 104 | 105 | 106 | 155 | 156 | 157 | 158 | 159
            | 160 | 161 | 162 | 190 => { pc += 1; }
            62 => break,
            63 => {
                let v = src(th, 0, data)[0];
                if (v != 0) == (ins.token >> 18 & 1 != 0) { break; }
                pc += 1;
            }
            48 => { ctrl.push((48, pc)); pc += 1; }
            22 => {
                if let Some(&(_, s)) = ctrl.last() { pc = s + 1; } else { pc += 1; }
            }
            2 => { // break
                match ctrl.iter().rposition(|&(k, _)| k == 48 || k == 76) {
                    Some(pos) => {
                        let (_, s) = ctrl[pos];
                        ctrl.truncate(pos);
                        pc = match_end[s] + 1;
                    }
                    None => break,
                }
            }
            3 => { // breakc
                let v = src(th, 0, data)[0];
                if (v != 0) == (ins.token >> 18 & 1 != 0) {
                    match ctrl.iter().rposition(|&(k, _)| k == 48 || k == 76) {
                        Some(pos) => {
                            let (_, s) = ctrl[pos];
                            ctrl.truncate(pos);
                            pc = match_end[s] + 1;
                        }
                        None => break,
                    }
                } else { pc += 1; }
            }
            7 | 8 => { // continue / continuec
                let go = op == 7 || {
                    let v = src(th, 0, data)[0];
                    (v != 0) == (ins.token >> 18 & 1 != 0)
                };
                if go {
                    match ctrl.iter().rposition(|&(k, _)| k == 48) {
                        Some(pos) => {
                            let (_, s) = ctrl[pos];
                            ctrl.truncate(pos + 1);
                            pc = s + 1;
                        }
                        None => pc += 1,
                    }
                } else { pc += 1; }
            }
            31 => { // if
                let v = src(th, 0, data)[0];
                if (v != 0) == (ins.token >> 18 & 1 != 0) {
                    ctrl.push((31, pc));
                    pc += 1;
                } else if else_at[pc] != usize::MAX {
                    ctrl.push((31, pc));
                    pc = else_at[pc] + 1;
                } else {
                    pc = match_end[pc] + 1;
                }
            }
            18 => { // else: reached from then-branch, skip to endif
                pc = match_end[pc] + 1;
                if matches!(ctrl.last(), Some(&(31, _))) { ctrl.pop(); }
            }
            21 => {
                if matches!(ctrl.last(), Some(&(31, _))) { ctrl.pop(); }
                pc += 1;
            }
            76 => {
                switch_val = src(th, 0, data)[0];
                switch_matched = false;
                ctrl.push((76, pc));
                pc += 1;
            }
            6 => { // case
                let v = src(th, 0, data)[0];
                if v == switch_val { switch_matched = true; pc += 1; }
                else if switch_matched { pc += 1; }
                else {
                    // skip to next case/default/endswitch at this level
                    let end = ctrl.last().map(|&(_, s)| match_end[s]).unwrap_or(pc);
                    let mut q = pc + 1;
                    let mut depth = 0i32;
                    while q < end {
                        match prog.instrs[q].op {
                            31 | 48 | 76 => depth += 1,
                            21 | 22 | 23 => depth -= 1,
                            6 | 10 if depth == 0 => break,
                            _ => {}
                        }
                        q += 1;
                    }
                    pc = q;
                }
            }
            10 => { pc += 1; } // default
            23 => {
                if matches!(ctrl.last(), Some(&(76, _))) { ctrl.pop(); }
                pc += 1;
            }
            54 => { let v = src(th, 1, data); dst_write!(0, v); pc += 1; }
            55 => {
                let c = src(th, 1, data);
                let a = src(th, 2, data);
                let bb = src(th, 3, data);
                dst_write!(0, std::array::from_fn(|k| if c[k] != 0 { a[k] } else { bb[k] }));
                pc += 1;
            }
            77 => { // sincos
                let v = src(th, 2, data);
                dst_write!(0, std::array::from_fn(|k| b(f(v[k]).sin())));
                dst_write!(1, std::array::from_fn(|k| b(f(v[k]).cos())));
                pc += 1;
            }
            38 | 81 | 78 | 132 | 133 => { // imul/umul/udiv/uaddc/usubb dst,dst,src,src
                let a = src(th, 2, data);
                let bb = src(th, 3, data);
                let (lo, hi): ([u32; 4], [u32; 4]) = match op {
                    38 => (std::array::from_fn(|k| (a[k] as i32).wrapping_mul(bb[k] as i32) as u32),
                           std::array::from_fn(|k| (((a[k] as i32 as i64) * (bb[k] as i32 as i64)) >> 32) as u32)),
                    81 => (std::array::from_fn(|k| a[k].wrapping_mul(bb[k])),
                           std::array::from_fn(|k| (((a[k] as u64) * (bb[k] as u64)) >> 32) as u32)),
                    78 => (std::array::from_fn(|k| if bb[k] == 0 { u32::MAX } else { a[k] / bb[k] }),
                           std::array::from_fn(|k| if bb[k] == 0 { a[k] } else { a[k] % bb[k] })),
                    132 => (std::array::from_fn(|k| a[k].wrapping_add(bb[k])),
                            std::array::from_fn(|k| (a[k] as u64 + bb[k] as u64 > u32::MAX as u64) as u32)),
                    _ => (std::array::from_fn(|k| a[k].wrapping_sub(bb[k])),
                          std::array::from_fn(|k| (a[k] < bb[k]) as u32)),
                };
                if ins.ops[0].reg != 13 { dst_write!(0, hi); }
                if ins.ops[1].reg != 13 { dst_write!(1, lo); }
                pc += 1;
            }
            142 => { // swapc dst,dst,cond,src,src
                let c = src(th, 2, data);
                let a = src(th, 3, data);
                let bb = src(th, 4, data);
                dst_write!(0, std::array::from_fn(|k| if c[k] != 0 { bb[k] } else { a[k] }));
                dst_write!(1, std::array::from_fn(|k| if c[k] != 0 { a[k] } else { bb[k] }));
                pc += 1;
            }
            163 | 165 | 167 => { // ld_uav_typed / ld_raw / ld_structured
                let res = ins.ops[ins.ops.len() - 1].clone();
                let a = src(th, 1, data);
                let bo = if op == 167 { Some(src(th, 2, data)) } else { None };
                let off = if op == 163 {
                    // typed: coord * 16 (vec4 texel; format refinement later)
                    a[0] as usize * 16
                } else { addr(prog, &res, a, bo) };
                let val = if res.reg == 31 {
                    let slot = res.indices.first().map(|x| x.imm).unwrap_or(0) as u32;
                    match tgsm.get(&slot) {
                        Some(d) => std::array::from_fn(|k| read_u32(d, off + k * 4)),
                        None => [0; 4],
                    }
                } else {
                    let id = resource_id(&res, bind);
                    match data.get(&id) {
                        Some(d) => std::array::from_fn(|k| read_u32(d, off + k * 4)),
                        None => [0; 4],
                    }
                };
                dst_write!(0, val);
                pc += 1;
            }
            164 | 166 | 168 => { // store_uav_typed / store_raw / store_structured
                let res = ins.ops[0].clone();
                let a = src(th, 1, data);
                let (bo, val) = if op == 168 {
                    (Some(src(th, 2, data)), src(th, 3, data))
                } else { (None, src(th, 2, data)) };
                let off = if op == 164 { a[0] as usize * 16 }
                          else { addr(prog, &res, a, bo) };
                let mask = if res.ncomp == 1 { 1 } else { res.sel & 0xf };
                if res.reg == 31 {
                    let slot = res.indices.first().map(|x| x.imm).unwrap_or(0) as u32;
                    if let Some(d) = tgsm.get_mut(&slot) {
                        for k in 0..4 {
                            if mask >> k & 1 != 0 { write_u32(d, off + k * 4, val[k]); }
                        }
                    }
                } else {
                    let id = resource_id(&res, bind);
                    if let Some(d) = data.get_mut(&id) {
                        for k in 0..4 {
                            if mask >> k & 1 != 0 { write_u32(d, off + k * 4, val[k]); }
                        }
                    }
                }
                pc += 1;
            }
            169..=189 => {
                atomic(th, ins, bind, data, counters, tgsm)?;
                pc += 1;
            }
            45 | 46 | 71 | 72 | 109 | 127 => {
                let val = texture_op(th, ins, bind, data);
                dst_write!(0, val);
                pc += 1;
            }
            61 | 121 => { // resinfo / bufinfo: element count in x
                let res = ins.ops[ins.ops.len() - 1].clone();
                let id = resource_id(&res, bind);
                let len = data.get(&id).map(|d| d.len()).unwrap_or(0);
                let slot = res.indices.first().map(|x| x.imm).unwrap_or(0) as u32;
                let stride = prog.strides.get(&(res.reg, slot)).copied().unwrap_or(16).max(1);
                dst_write!(0, [(len / stride) as u32, 0, 0, 0]);
                pc += 1;
            }
            _ => {
                // Generic ALU: dst, src[, src[, src]]
                let a = if ins.ops.len() > 1 { src(th, 1, data) } else { [0; 4] };
                let bb = if ins.ops.len() > 2 { src(th, 2, data) } else { [0; 4] };
                let cc = if ins.ops.len() > 3 { src(th, 3, data) } else { [0; 4] };
                let dd = if ins.ops.len() > 4 { src(th, 4, data) } else { [0; 4] };
                let tok = ins.token;
                let out: [u32; 4] = std::array::from_fn(|k| {
                    let (x, y, z, w) = (a[k], bb[k], cc[k], dd[k]);
                    let (fx, fy, fz) = (f(x), f(y), f(z));
                    match op {
                        0 => b(sat(tok, fx + fy)),
                        14 => b(sat(tok, fx / fy)),
                        15 => b(sat(tok, fx * fy + f(a[1]) * f(bb[1]))),
                        16 => b(sat(tok, (0..3).map(|i| f(a[i]) * f(bb[i])).sum())),
                        17 => b(sat(tok, (0..4).map(|i| f(a[i]) * f(bb[i])).sum())),
                        25 => b(sat(tok, fx.exp2())),
                        26 => b(sat(tok, fx - fx.floor())),
                        27 => fx as i32 as u32,
                        28 => fx as u32,
                        43 => b(sat(tok, x as i32 as f32)),
                        47 => b(sat(tok, fx.log2())),
                        50 => b(sat(tok, fx * fy + fz)),
                        51 => b(sat(tok, fx.min(fy))),
                        52 => b(sat(tok, fx.max(fy))),
                        56 => b(sat(tok, fx * fy)),
                        64 => b(sat(tok, fx.round_ties_even())),
                        65 => b(sat(tok, fx.floor())),
                        66 => b(sat(tok, fx.ceil())),
                        67 => b(sat(tok, fx.trunc())),
                        68 => b(sat(tok, 1.0 / fx.sqrt())),
                        75 => b(sat(tok, fx.sqrt())),
                        86 => b(sat(tok, x as f32)),
                        129 => b(sat(tok, 1.0 / fx)),
                        130 => f32_to_f16(fx) as u32,
                        131 => b(f16_to_f32(x as u16)),
                        1 => x & y, 60 => x | y, 87 => x ^ y, 59 => !x,
                        30 => x.wrapping_add(y),
                        35 => (x as i32).wrapping_mul(y as i32).wrapping_add(z as i32) as u32,
                        36 => (x as i32).max(y as i32) as u32,
                        37 => (x as i32).min(y as i32) as u32,
                        40 => (x as i32).wrapping_neg() as u32,
                        41 => x << (y & 31),
                        42 => ((x as i32) >> (y & 31)) as u32,
                        85 => x >> (y & 31),
                        82 => x.wrapping_mul(y).wrapping_add(z),
                        83 => x.max(y), 84 => x.min(y),
                        24 => if fx == fy { u32::MAX } else { 0 },
                        29 => if fx >= fy { u32::MAX } else { 0 },
                        49 => if fx < fy { u32::MAX } else { 0 },
                        57 => if fx != fy { u32::MAX } else { 0 },
                        32 => if x == y { u32::MAX } else { 0 },
                        33 => if (x as i32) >= (y as i32) { u32::MAX } else { 0 },
                        34 => if (x as i32) < (y as i32) { u32::MAX } else { 0 },
                        39 => if x != y { u32::MAX } else { 0 },
                        79 => if x < y { u32::MAX } else { 0 },
                        80 => if x >= y { u32::MAX } else { 0 },
                        134 => x.count_ones(),
                        135 => if x == 0 { u32::MAX } else { 31 - x.leading_zeros() },
                        136 => if x == 0 { u32::MAX } else { x.trailing_zeros() },
                        137 => if (x as i32) < 0 { 31 - (!x).leading_zeros() }
                               else if x == 0 { u32::MAX }
                               else { 31 - x.leading_zeros() },
                        138 => { // ubfe width, offset, val
                            let (wd, off) = (x & 31, y & 31);
                            if wd == 0 { 0 } else { (z >> off) & ((1u64 << wd) - 1) as u32 }
                        }
                        139 => {
                            let (wd, off) = (x & 31, y & 31);
                            if wd == 0 { 0 } else {
                                let v = (z >> off) & ((1u64 << wd) - 1) as u32;
                                let sh = 32 - wd;
                                (((v << sh) as i32) >> sh) as u32
                            }
                        }
                        140 => { // bfi width, offset, val, base
                            let (wd, off) = (x & 31, y & 31);
                            let m = if wd == 0 { 0 } else { (((1u64 << wd) - 1) as u32) << off };
                            (z << off) & m | w & !m
                        }
                        141 => x.reverse_bits(),
                        _ => 0,
                    }
                });
                // dp2/dp3/dp4 replicate the scalar across masked comps.
                dst_write!(0, out);
                pc += 1;
            }
        }
    }
    Ok(steps)
}


/// Decode one texel/element at byte offset per DXGI format.
/// Float/unorm formats return f32 bits; uint/sint return raw ints.
fn decode_texel(data: &[u8], off: usize, fmt: u32) -> [u32; 4] {
    let u16at = |o: usize| -> u16 {
        if o + 2 <= data.len() { u16::from_le_bytes(data[o..o+2].try_into().unwrap()) } else { 0 }
    };
    match fmt {
        2 | 3 | 4 => std::array::from_fn(|k| read_u32(data, off + k * 4)),
        6 | 7 | 8 | 9 => [read_u32(data, off), read_u32(data, off + 4),
                          read_u32(data, off + 8), 0x3f800000],
        10 => std::array::from_fn(|k| b(f16_to_f32(u16at(off + k * 2)))),
        11 | 12 | 13 => std::array::from_fn(|k| u16at(off + k * 2) as u32),
        16 | 17 | 18 | 19 => [b(f16_to_f32(u16at(off))), b(f16_to_f32(u16at(off + 2))),
                               0, 0x3f800000],
        24 => { let v = read_u32(data, off);
                [b((v & 0x3ff) as f32 / 1023.0), b((v >> 10 & 0x3ff) as f32 / 1023.0),
                 b((v >> 20 & 0x3ff) as f32 / 1023.0), b((v >> 30) as f32 / 3.0)] }
        26 => { let v = read_u32(data, off);
                let f11 = |x: u32| -> f32 {
                    let e = (x >> 6) & 0x1f; let m = x & 0x3f;
                    if e == 0 { m as f32 * 2f32.powi(-20) }
                    else if e == 31 { if m == 0 { f32::INFINITY } else { f32::NAN } }
                    else { (1.0 + m as f32 / 64.0) * 2f32.powi(e as i32 - 15) }
                };
                let f10 = |x: u32| -> f32 {
                    let e = (x >> 5) & 0x1f; let m = x & 0x1f;
                    if e == 0 { m as f32 * 2f32.powi(-19) }
                    else if e == 31 { if m == 0 { f32::INFINITY } else { f32::NAN } }
                    else { (1.0 + m as f32 / 32.0) * 2f32.powi(e as i32 - 15) }
                };
                [b(f11(v & 0x7ff)), b(f11(v >> 11 & 0x7ff)), b(f10(v >> 22 & 0x3ff)),
                 0x3f800000] }
        28 | 29 | 87 | 88 | 91 | 93 => {
            let v = read_u32(data, off);
            std::array::from_fn(|k| b((v >> (8 * k) & 0xff) as f32 / 255.0))
        }
        30 | 32 => { let v = read_u32(data, off);
                     std::array::from_fn(|k| v >> (8 * k) & 0xff) }
        41 | 42 | 43 | 44 => [read_u32(data, off), 0, 0, 0x3f800000],
        54 => [b(f16_to_f32(u16at(off))), 0, 0, 0x3f800000],
        56 => [b(u16at(off) as f32 / 65535.0), 0, 0, 0x3f800000],
        61 => [b(data.get(off).copied().unwrap_or(0) as f32 / 255.0), 0, 0, 0x3f800000],
        62 | 64 => [data.get(off).copied().unwrap_or(0) as u32, 0, 0, 1],
        _ => std::array::from_fn(|k| read_u32(data, off + k * 4)),
    }
}

fn fmt_bpp(fmt: u32) -> usize {
    match fmt {
        1 | 2 | 3 | 4 => 16,
        6 | 7 | 8 | 9 | 10 | 11 | 12 | 13 => 8,
        16 | 17 | 18 | 19 | 24 | 25 | 26 | 28 | 29 | 30 | 31 | 32
        | 41 | 42 | 43 | 44 | 87 | 88 | 91 | 93 => 4,
        54 | 56 => 2,
        61 | 62 | 64 => 1,
        _ => 16,
    }
}

/// ld / ld_ms / sample_l / sample_clz / gather4 / gather4_po against the
/// CPU backing store (nearest texel; mip 0 — backing holds base level).
fn texture_op(th: &Thread, ins: &Instr, bind: &Bindings,
              data: &HashMap<u64, Vec<u8>>) -> [u32; 4] {
    let op = ins.op;
    // resource operand position: ld 2, sample 2, gather4 2, gather4_po 3
    let res_i = if op == 127 { 3 } else { 2 };
    let res = &ins.ops[res_i];
    let slot = res.indices.first().map(|x| x.imm).unwrap_or(0) as usize;
    let id = resource_id(res, bind);
    let Some(buf) = data.get(&id) else { return [0; 4] };
    let view_fmt = bind.srv_fmt.get(slot).copied().unwrap_or(0);
    let (w, h, tex_fmt) = bind.tex.get(&id).copied().unwrap_or((0, 0, 0));
    let fmt = if view_fmt != 0 { view_fmt } else { tex_fmt };
    let bpp = fmt_bpp(fmt);
    let coord = th.read(&ins.ops[1], data, bind);
    let texel = |x: i64, y: i64| -> [u32; 4] {
        if w > 0 && h > 0 {
            let cx = x.clamp(0, w as i64 - 1) as usize;
            let cy = y.clamp(0, h as i64 - 1) as usize;
            decode_texel(buf, (cy * w as usize + cx) * bpp, fmt)
        } else {
            decode_texel(buf, (x.max(0) as usize) * bpp, fmt)
        }
    };
    match op {
        45 | 46 => texel(coord[0] as i32 as i64, coord[1] as i32 as i64),
        71 => { // sample_c_lz: compare ref (operand 4) against depth texel
            let u = f(coord[0]); let v = f(coord[1]);
            let t = texel((u * w.max(1) as f32) as i64, (v * h.max(1) as f32) as i64);
            let refv = th.read(&ins.ops[4], data, bind)[0];
            [b(if f(refv) <= f(t[0]) { 1.0 } else { 0.0 }), 0, 0, 0]
        }
        72 => {
            let u = f(coord[0]); let v = f(coord[1]);
            texel((u * w.max(1) as f32) as i64, (v * h.max(1) as f32) as i64)
        }
        109 | 127 => { // gather4: red of 2x2 footprint (w,z,y,x order)
            let u = f(coord[0]); let v = f(coord[1]);
            let (mut bx, mut by) = ((u * w.max(1) as f32 - 0.5).floor() as i64,
                                    (v * h.max(1) as f32 - 0.5).floor() as i64);
            if op == 127 {
                let off = th.read(&ins.ops[2], data, bind);
                bx += off[0] as i32 as i64;
                by += off[1] as i32 as i64;
            }
            [texel(bx, by + 1)[0], texel(bx + 1, by + 1)[0],
             texel(bx + 1, by)[0], texel(bx, by)[0]]
        }
        _ => [0; 4],
    }
}

fn atomic(th: &mut Thread, ins: &Instr, bind: &Bindings,
          data: &mut HashMap<u64, Vec<u8>>,
          counters: &mut HashMap<u64, u32>,
          tgsm: &mut HashMap<u32, Vec<u8>>) -> Result<(), String> {
    let prog = th.prog;
    let op = ins.op;
    if op == 178 || op == 179 {
        // imm_atomic_alloc/consume dst, uav
        let res = ins.ops[1].clone();
        let id = resource_id(&res, bind);
        let c = counters.entry(id).or_insert(0);
        let old = if op == 178 { let o = *c; *c += 1; o }
                  else { *c = c.saturating_sub(1); *c };
        let o = ins.ops[0].clone();
        th.write(&o, [old, 0, 0, 0], data, bind);
        return Ok(());
    }
    // imm_atomic_*: dstOrig, res, offset, [cmp,] val
    // atomic_*: res, offset, [cmp,] val
    let imm = op >= 180;
    let res_i = if imm { 1 } else { 0 };
    let res = ins.ops[res_i].clone();
    let off_v = th.read(&ins.ops[res_i + 1], data, bind);
    let stride = {
        let slot = res.indices.first().map(|x| x.imm).unwrap_or(0) as u32;
        prog.strides.get(&(res.reg, slot)).copied().unwrap_or(0)
    };
    let off = if stride > 0 {
        off_v[0] as usize * stride + off_v[1] as usize
    } else { off_v[0] as usize };
    let (cmp, val) = if op == 172 || op == 185 {
        (th.read(&ins.ops[res_i + 2], data, bind)[0],
         th.read(&ins.ops[res_i + 3], data, bind)[0])
    } else {
        (0, th.read(&ins.ops[res_i + 2], data, bind)[0])
    };
    let apply = |old: u32| -> u32 {
        match op {
            169 | 181 => old & val,
            170 | 182 => old | val,
            171 | 183 => old ^ val,
            172 | 185 => if old == cmp { val } else { old },
            173 | 180 => old.wrapping_add(val),
            174 | 186 => (old as i32).max(val as i32) as u32,
            175 | 187 => (old as i32).min(val as i32) as u32,
            176 | 188 => old.max(val),
            177 | 189 => old.min(val),
            184 => val,
            _ => old,
        }
    };
    let old = if res.reg == 31 {
        let slot = res.indices.first().map(|x| x.imm).unwrap_or(0) as u32;
        match tgsm.get_mut(&slot) {
            Some(d) => { let o = read_u32(d, off); write_u32(d, off, apply(o)); o }
            None => 0,
        }
    } else {
        let id = resource_id(&res, bind);
        match data.get_mut(&id) {
            Some(d) => { let o = read_u32(d, off); write_u32(d, off, apply(o)); o }
            None => 0,
        }
    };
    if imm {
        let o = ins.ops[0].clone();
        th.write(&o, [old, 0, 0, 0], data, bind);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn operand(reg: u32, idx: Option<u32>, sel: u32, sel_mode: u32) -> Vec<u32> {
        let dim = if idx.is_some() { 1 } else { 0 };
        let mut t = 2 | (sel_mode << 2) | (sel << 4) | (reg << 12) | (dim << 20);
        if dim == 1 { t |= 0 << 22; }
        let mut v = vec![t];
        if let Some(i) = idx { v.push(i); }
        v
    }
    fn instr(op: u32, parts: Vec<Vec<u32>>) -> Vec<u32> {
        let body: Vec<u32> = parts.concat();
        let mut v = vec![op | (((body.len() + 1) as u32) << 24)];
        v.extend(body);
        v
    }
    fn dxbc(toks: Vec<u32>) -> Vec<u8> {
        let mut shex = vec![5 << 16 | 5 << 4, (toks.len() + 2) as u32];
        shex.extend(toks);
        let mut out = Vec::new();
        out.extend_from_slice(b"DXBC");
        out.extend_from_slice(&[0u8; 20]);
        out.extend_from_slice(&(36 + 8 + shex.len() as u32 * 4).to_le_bytes());
        out.extend_from_slice(&1u32.to_le_bytes());
        out.extend_from_slice(&36u32.to_le_bytes());
        out.extend_from_slice(b"SHEX");
        out.extend_from_slice(&(shex.len() as u32 * 4).to_le_bytes());
        for t in shex { out.extend_from_slice(&t.to_le_bytes()); }
        out
    }

    #[test]
    fn compute_store_structured_from_thread_id() {
        // dcl_temps 1; dcl_thread_group 4,1,1; dcl_uav_structured u0, stride 16
        // mov r0, vThreadID; store_structured u0, r0.x, imm0, r0; ret
        let mut toks = Vec::new();
        toks.extend(instr(104, vec![vec![1]]));
        toks.extend(instr(155, vec![vec![4, 1, 1]]));
        toks.extend(instr(158, vec![operand(30, Some(0), 0xf, 0), vec![16]]));
        toks.extend(instr(54, vec![operand(0, Some(0), 0xf, 0),
                                   operand(32, None, 0xe4, 1)]));
        let imm0 = vec![1 | (1 << 2) | (0 << 4) | (4 << 12), 0];
        toks.extend(instr(168, vec![operand(30, Some(0), 0xf, 0),
                                    operand(0, Some(0), 0, 2), imm0,
                                    operand(0, Some(0), 0xe4, 1)]));
        toks.extend(instr(62, vec![]));
        let prog = decode(&dxbc(toks)).expect("decode");
        let mut data: HashMap<u64, Vec<u8>> = HashMap::new();
        data.insert(7, vec![0u8; 64]);
        let bind = Bindings { srvs: vec![], uavs: vec![7], cbs: vec![], tex: HashMap::new(), srv_fmt: vec![], uav_fmt: vec![], cb_data: vec![] };
        let mut counters = HashMap::new();
        let (threads, _) = dispatch(&prog, [1, 1, 1], &bind, &mut data, &mut counters)
            .expect("dispatch");
        assert_eq!(threads, 4);
        for i in 0..4 {
            assert_eq!(read_u32(&data[&7], i * 16), i as u32);
        }
    }

    #[test]
    fn unsupported_opcode_rejected_before_exec() {
        // sample (69) is not executed by this interpreter.
        let toks = instr(69, vec![operand(0, Some(0), 0xf, 0),
                                  operand(0, Some(0), 0xe4, 1),
                                  operand(7, Some(0), 0xe4, 1),
                                  operand(6, Some(0), 0xe4, 1)]);
        assert!(decode(&dxbc(toks)).is_err());
    }
}
