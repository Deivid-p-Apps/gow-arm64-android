#ifndef GOW_GUEST_H
#define GOW_GUEST_H
/* Runtime interface seen by recompiled game code (gow_game.c).
 *
 * Control flow model: generated functions do not call each other directly.
 * They set the next function through the runtime and return (C return) to the
 * central dispatch loop in gow_run(). This makes call/ret/tail-jmp exact. */
#include <stdint.h>

#include "gow_cpu.h"

typedef void (*GowFunc)(GowCpu*);
typedef struct { uint32_t rva; GowFunc fn; } GowFuncEntry;

/* Register access into the flat 64-bit GPR file. */
#define GOW_REG(cpu, name) ((cpu)->gpr.name)
#define GOW_FLAGS(cpu) ((cpu)->flags)

/* --- integer ------------------------------------------------------------ */
uint64_t gow_add64(GowCpu* cpu, uint64_t a, uint64_t b, uint32_t size_bits);
uint64_t gow_incdec64(GowCpu* cpu, uint64_t a, uint32_t size_bits, uint32_t dec);
uint64_t gow_sub64(GowCpu* cpu, uint64_t a, uint64_t b, uint32_t size_bits);
uint64_t gow_logic64(GowCpu* cpu, uint64_t r, uint32_t size_bits);
uint64_t gow_shift(GowCpu* cpu, uint64_t v, uint64_t n, uint32_t size_bits, uint32_t op);
uint64_t gow_bt(GowCpu* cpu, uint64_t a, uint64_t i, uint32_t size_bits, uint32_t op);
uint64_t gow_bsf(GowCpu* cpu, uint64_t v);
uint64_t gow_bsr(GowCpu* cpu, uint64_t v);
void     gow_stos(GowCpu* cpu, uint32_t size, uint32_t rep);
void     gow_lahf(GowCpu* cpu);
void     gow_sahf(GowCpu* cpu);
void     gow_cpuid(GowCpu* cpu);
uint64_t gow_test_cc(GowCpu* cpu, uint32_t cc); /* 0=O,1=NO,2=B,3=AE,4=E,5=NE,6=BE,7=A,8=S,9=NS,10=P,11=NP,12=L,13=GE,14=LE,15=G */

/* --- memory ------------------------------------------------------------- */
uint64_t gow_load(GowCpu* cpu, uint64_t addr, uint32_t size);   /* size 1/2/4/8 */
void     gow_store(GowCpu* cpu, uint64_t addr, uint64_t v, uint32_t size);
uint64_t gow_cmpxchg(GowCpu* cpu, uint64_t addr, uint64_t expected, uint64_t newv, uint32_t size);
uint64_t gow_xchg(GowCpu* cpu, uint64_t addr, uint64_t v, uint32_t size);
uint64_t gow_xadd(GowCpu* cpu, uint64_t addr, uint64_t v, uint32_t size);
uint64_t gow_lock_rmw(GowCpu* cpu, uint64_t addr, uint64_t v, uint32_t size, uint32_t op);
uint64_t gow_bt_mem(GowCpu* cpu, uint64_t addr, uint64_t i, uint32_t size, uint32_t op);
uint64_t gow_pop64(GowCpu* cpu);
void     gow_push64(GowCpu* cpu, uint64_t v);
void     gow_load128(GowCpu* cpu, uint64_t addr, uint8_t out[16]);
void     gow_store128(GowCpu* cpu, uint64_t addr, const uint8_t v[16]);
void     gow_load_xmm(GowCpu* cpu, uint32_t reg, uint64_t addr);
void     gow_store_xmm(GowCpu* cpu, uint32_t reg, uint64_t addr);

/* --- control flow (set next + return to loop) --------------------------- */
void gow_call(GowCpu* cpu, uint32_t target_rva, uint32_t return_rva);
void gow_jump(GowCpu* cpu, uint32_t target_rva);   /* also used for jcc taken */
void gow_call_indirect(GowCpu* cpu, uint64_t target_va);
void gow_ret(GowCpu* cpu);
void gow_import_call(GowCpu* cpu, uint32_t iat_rva); /* Win32/NT API from IAT */
void gow_trampoline(GowCpu* cpu, uint32_t target_rva);
void gow_call_ptr(GowCpu* cpu, uint64_t target_va);

/* --- xmm helpers (scalar + packed, minimal but exact) ------------------- */
void     gow_xmm_movaps(GowCpu* cpu, int dst, int src);
void     gow_xmm_pxor(GowCpu* cpu, int dst, int src);
void     gow_xmm_padd(GowCpu* cpu, int dst, int src, uint32_t size);
void     gow_xmm_psub(GowCpu* cpu, int dst, int src, uint32_t size);
void     gow_xmm_pand(GowCpu* cpu, int dst, int src);
void     gow_xmm_por(GowCpu* cpu, int dst, int src);
void     gow_xmm_pcmpeq(GowCpu* cpu, int dst, int src, uint32_t size);
void     gow_xmm_arith_ps(GowCpu* cpu, int dst, int src, uint32_t op); /* 0=add 1=sub 2=mul 3=div */
void     gow_xmm_arith_ss(GowCpu* cpu, int dst, int src, uint32_t op);
uint64_t gow_xmm_read_u32(GowCpu* cpu, int reg, uint32_t lane);
void     gow_xmm_write_u32(GowCpu* cpu, int reg, uint32_t lane, uint64_t v);
void     gow_xmm_unpck(GowCpu* cpu, int dst, int src, uint32_t elem, uint32_t hi);
void     gow_xmm_punpck(GowCpu* cpu, int dst, int src, uint32_t elem, uint32_t hi);
void     gow_xmm_shift(GowCpu* cpu, int dst, uint32_t bytes, uint32_t op, uint32_t size);
void     gow_xmm_pshufd(GowCpu* cpu, int dst, int src, uint32_t imm);
void     gow_xmm_pmovmskb(GowCpu* cpu, int dst, int src);
uint64_t gow_imul64(GowCpu* cpu, uint64_t a, uint64_t b, uint32_t size_bits);
void     gow_mul_rax_rdx(GowCpu* cpu, uint64_t b, uint32_t size_bits);
void     gow_imul_rax_rdx(GowCpu* cpu, uint64_t b, uint32_t size_bits);
void     gow_div_rax_rdx(GowCpu* cpu, uint64_t b, uint32_t size_bits, uint32_t signed_);
int64_t  gow_div_sse(GowCpu* cpu, int64_t a, int64_t b);
uint64_t gow_popfq(GowCpu* cpu);
void     gow_pushfq(GowCpu* cpu);

void     gow_xmm_pandn(GowCpu* cpu, int dst, int src);
void     gow_xmm_pcmpgt(GowCpu* cpu, int dst, int src, uint32_t size);
void     gow_xmm_pmax(GowCpu* cpu, int dst, int src, uint32_t size, uint32_t sign);
void     gow_xmm_arith_pd(GowCpu* cpu, int dst, int src, uint32_t op);
void     gow_xmm_arith_sd(GowCpu* cpu, int dst, int src, uint32_t op);
void     gow_xmm_sqrt(GowCpu* cpu, int dst, int src, uint32_t is_double, uint32_t scalar);
void     gow_xmm_rsqrt(GowCpu* cpu, int dst, int src);
void     gow_xmm_rcp(GowCpu* cpu, int dst, int src);
void     gow_xmm_minmax(GowCpu* cpu, int dst, int src, uint32_t max, uint32_t mode);
void     gow_xmm_movhl(GowCpu* cpu, int dst, int src);
void     gow_xmm_movlh(GowCpu* cpu, int dst, int src);
void     gow_xmm_shufps(GowCpu* cpu, int dst, int src, uint32_t imm);
void     gow_xmm_shufpd(GowCpu* cpu, int dst, int src, uint32_t imm);
void     gow_xmm_movmsk(GowCpu* cpu, int dst, int src);
void     gow_xmm_comis(GowCpu* cpu, int dst, int src, uint32_t is_double);
void     gow_xmm_cmpps(GowCpu* cpu, int dst, int src, uint32_t pred, uint32_t kind);
void     gow_xmm_andn(GowCpu* cpu, int dst, int src);
void     gow_xmm_from_gpr(GowCpu* cpu, int xreg, uint64_t val, uint32_t movq);
void     gow_xmm_to_gpr(GowCpu* cpu, int xreg, uint32_t movq, uint32_t dst_idx);
void     gow_xmm_cvt_xx(GowCpu* cpu, int dst, int src, uint32_t op);
void     gow_xmm_cvt_g2x(GowCpu* cpu, int dst, uint32_t op, uint64_t val, uint32_t width);
uint64_t gow_xmm_cvt_x2g(GowCpu* cpu, int src, uint32_t op, uint32_t width);
void     gow_xmm_to_gpr_val(GowCpu* cpu, int dst, uint64_t v);
uint64_t gow_xmm_lane0(GowCpu* cpu, int reg);
uint64_t gow_xmm_lane1(GowCpu* cpu, int reg);
void     gow_xmm_movd_reg(GowCpu* cpu, int dst, int src, uint32_t movq);
uint64_t gow_xmm_movmsk_val(GowCpu* cpu, int src);
uint64_t gow_xmm_movmsk_pd_val(GowCpu* cpu, int src);
void     gow_movs(GowCpu* cpu, uint32_t size, uint32_t rep);
void     gow_lods(GowCpu* cpu, uint32_t size, uint32_t rep);
void     gow_scas(GowCpu* cpu, uint32_t size, uint32_t rep);
void     gow_cmps(GowCpu* cpu, uint32_t size, uint32_t rep);
void     gow_enter(GowCpu* cpu, uint64_t frame, uint64_t level);
void     gow_ldmxcsr(GowCpu* cpu, uint64_t addr);
void     gow_stmxcsr(GowCpu* cpu, uint64_t addr);
void     gow_xmm_pack(GowCpu* cpu, int dst, int src, uint32_t elem, uint32_t sign);
void     gow_xmm_pshufb(GowCpu* cpu, int dst, int src);
void     gow_xmm_pabs(GowCpu* cpu, int dst, int src, uint32_t elem);
void     gow_xmm_pmulld(GowCpu* cpu, int dst, int src);
void     gow_xmm_pminmax(GowCpu* cpu, int dst, int src, uint32_t elem, uint32_t max, uint32_t sign);
void     gow_xmm_pshuf_hw(GowCpu* cpu, int dst, uint32_t sel, uint32_t high);
uint64_t gow_xmm_pextrw(GowCpu* cpu, int src, uint32_t imm);
void     gow_xmm_pinsrw(GowCpu* cpu, int dst, uint64_t val, uint32_t imm);
void     gow_xmm_pmovsx(GowCpu* cpu, int dst, int src, uint32_t size, uint32_t sign);
void     gow_x87_push(GowCpu* cpu, double v);
double   gow_x87_pop(GowCpu* cpu);
double   gow_x87_get(GowCpu* cpu, uint32_t i);
void     gow_x87_set(GowCpu* cpu, uint32_t i, double v);
void     gow_x87_arith(GowCpu* cpu, uint32_t i, uint32_t op, uint32_t pop);
void     gow_x87_arith_m(GowCpu* cpu, double m, uint32_t op, uint32_t pop);
void     gow_x87_ld(GowCpu* cpu, double m, uint32_t is_f32);
void     gow_x87_com(GowCpu* cpu, uint32_t i, uint32_t pop);
void     gow_x87_com_m(GowCpu* cpu, double m, uint32_t pop);
void     gow_x87_fucomi(GowCpu* cpu, uint32_t i, uint32_t pop);
void     gow_x87_fxch(GowCpu* cpu, uint32_t i);
uint64_t gow_x87_fstsw(GowCpu* cpu);
uint64_t gow_x87_fnstcw(GowCpu* cpu);
void     gow_x87_fldcw(GowCpu* cpu, uint64_t v);
void     gow_x87_init(GowCpu* cpu);
void     gow_x87_fild(GowCpu* cpu, uint64_t raw, uint32_t size_bits);
double   gow_x87_i2f(GowCpu* cpu, uint64_t raw, uint32_t size_bits);
int64_t  gow_x87_fist(GowCpu* cpu, uint32_t size_bits, uint32_t pop, uint32_t trunc);
void     gow_x87_fcmov(GowCpu* cpu, uint32_t i, uint32_t cc);
void     gow_x87_fnstenv(GowCpu* cpu, uint64_t addr);
void     gow_x87_fldenv(GowCpu* cpu, uint64_t addr);
void     gow_x87_frstor(GowCpu* cpu, uint64_t addr);
void     gow_xmm_punpck32(GowCpu* cpu, int dst, int src, uint32_t elem, uint32_t hi);
void     gow_xmm_punpck_wd(GowCpu* cpu, int dst, int src, uint32_t hi);
void     gow_xmm_punpck_qdq(GowCpu* cpu, int dst, int src, uint32_t hi);
void     gow_xmm_movhpd(GowCpu* cpu, int dst, int src);
void     gow_xmm_set_lane1(GowCpu* cpu, int reg, uint64_t v);
uint64_t gow_xmm_pmovmskb_val(GowCpu* cpu, int src);
void     gow_xmm_movshdup(GowCpu* cpu, int reg, int src);
void     gow_xmm_movsldup(GowCpu* cpu, int reg, int src);
void     gow_xmm_hadd(GowCpu* cpu, int dst, int src);
void     gow_xmm_blendps(GowCpu* cpu, int dst, int src, uint32_t imm);
void     gow_xmm_permilps(GowCpu* cpu, int dst, int src, uint32_t imm);
void     gow_xmm_roundps(GowCpu* cpu, int reg, int src, uint32_t imm);
void     gow_xmm_insertps(GowCpu* cpu, int dst, int src, uint32_t imm);
void     gow_xmm_addsubps(GowCpu* cpu, int dst, int src);
void     gow_xmm_palignr(GowCpu* cpu, int dst, int src, uint32_t imm);
uint64_t gow_rcl_rcr(GowCpu* cpu, uint64_t v, uint64_t count, uint32_t size_bits, uint32_t right);
uint64_t gow_teb_base(GowCpu* cpu);
void     gow_callee_save(GowCpu* cpu, uint64_t* out);
void     gow_callee_check(GowCpu* cpu, const uint64_t* before, uint32_t target_rva, uint32_t caller_rva);
void     gow_trace_enter(GowCpu* cpu, uint32_t rva);
uint64_t gow_fs_base(GowCpu* cpu);
void     gow_unimpl(GowCpu* cpu, uint32_t rva, uint32_t mnemonic);

/* Drive recompiled code starting at a function entry RVA. */
void     gow_run(GowCpu* cpu, uint32_t entry_rva);

/* Backward compatibility with previously generated shards: several helpers
 * gained an argument (explicit src / width / rep) after the CI shard asset
 * was lifted. Accept the old call forms with the old semantics (src=dst,
 * width=64, rep=0) so old generated C still compiles and links against the
 * current runtime; new generated code uses the full signatures above. */
#define GOW_PICK3(_1,_2,_3,NAME,...) NAME
#define GOW_PICK4(_1,_2,_3,_4,NAME,...) NAME
#define GOW_PICK5(_1,_2,_3,_4,_5,NAME,...) NAME
static inline void gow_xmm_rsqrt_2(GowCpu* cpu, int dst) { gow_xmm_rsqrt(cpu, dst, dst); }
static inline void gow_xmm_rcp_2(GowCpu* cpu, int dst) { gow_xmm_rcp(cpu, dst, dst); }
static inline void gow_xmm_sqrt_4(GowCpu* cpu, int dst, uint32_t d, uint32_t s) {
    gow_xmm_sqrt(cpu, dst, dst, d, s);
}
static inline void gow_xmm_cvt_g2x_4(GowCpu* cpu, int dst, uint32_t op, uint64_t v) {
    gow_xmm_cvt_g2x(cpu, dst, op, v, 64);
}
static inline uint64_t gow_xmm_cvt_x2g_3(GowCpu* cpu, int src, uint32_t op) {
    return gow_xmm_cvt_x2g(cpu, src, op, 64);
}
static inline void gow_stos_2(GowCpu* cpu, uint32_t size) { gow_stos(cpu, size, 0); }
static inline void gow_movs_2(GowCpu* cpu, uint32_t size) { gow_movs(cpu, size, 0); }
static inline void gow_lods_2(GowCpu* cpu, uint32_t size) { gow_lods(cpu, size, 0); }
static inline void gow_scas_2(GowCpu* cpu, uint32_t size) { gow_scas(cpu, size, 0); }
static inline void gow_cmps_2(GowCpu* cpu, uint32_t size) { gow_cmps(cpu, size, 0); }
static inline void gow_xmm_roundps_3(GowCpu* cpu, int reg, uint32_t imm) {
    gow_xmm_roundps(cpu, reg, reg, imm);
}
static inline void gow_xmm_movshdup_2(GowCpu* cpu, int reg) { gow_xmm_movshdup(cpu, reg, reg); }
static inline void gow_xmm_movsldup_2(GowCpu* cpu, int reg) { gow_xmm_movsldup(cpu, reg, reg); }
#define gow_xmm_rsqrt(...)    GOW_PICK3(__VA_ARGS__, gow_xmm_rsqrt, gow_xmm_rsqrt_2)(__VA_ARGS__)
#define gow_xmm_rcp(...)      GOW_PICK3(__VA_ARGS__, gow_xmm_rcp, gow_xmm_rcp_2)(__VA_ARGS__)
#define gow_xmm_sqrt(...)     GOW_PICK5(__VA_ARGS__, gow_xmm_sqrt, gow_xmm_sqrt_4)(__VA_ARGS__)
#define gow_xmm_cvt_g2x(...)  GOW_PICK5(__VA_ARGS__, gow_xmm_cvt_g2x, gow_xmm_cvt_g2x_4)(__VA_ARGS__)
#define gow_xmm_cvt_x2g(...)  GOW_PICK4(__VA_ARGS__, gow_xmm_cvt_x2g, gow_xmm_cvt_x2g_3)(__VA_ARGS__)
#define gow_stos(...)         GOW_PICK3(__VA_ARGS__, gow_stos, gow_stos_2)(__VA_ARGS__)
#define gow_movs(...)         GOW_PICK3(__VA_ARGS__, gow_movs, gow_movs_2)(__VA_ARGS__)
#define gow_lods(...)         GOW_PICK3(__VA_ARGS__, gow_lods, gow_lods_2)(__VA_ARGS__)
#define gow_scas(...)         GOW_PICK3(__VA_ARGS__, gow_scas, gow_scas_2)(__VA_ARGS__)
#define gow_cmps(...)         GOW_PICK3(__VA_ARGS__, gow_cmps, gow_cmps_2)(__VA_ARGS__)
#define gow_xmm_roundps(...)  GOW_PICK4(__VA_ARGS__, gow_xmm_roundps, gow_xmm_roundps_3)(__VA_ARGS__)
#define gow_xmm_movshdup(...) GOW_PICK3(__VA_ARGS__, gow_xmm_movshdup, gow_xmm_movshdup_2)(__VA_ARGS__)
#define gow_xmm_movsldup(...) GOW_PICK3(__VA_ARGS__, gow_xmm_movsldup, gow_xmm_movsldup_2)(__VA_ARGS__)
static inline void gow_xmm_pabs_3(GowCpu* cpu, int dst, int src) { gow_xmm_pabs(cpu, dst, src, 4); }
#define gow_xmm_pabs(...)     GOW_PICK4(__VA_ARGS__, gow_xmm_pabs, gow_xmm_pabs_3)(__VA_ARGS__)

#endif
