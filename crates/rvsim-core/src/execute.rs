use crate::cpu::{Hart, COUNTER_WRITTEN_CYCLE, COUNTER_WRITTEN_INSTRET, PRIV_M, PRIV_S, PRIV_U};
use crate::csr::{
    CSR_FCSR, CSR_MCYCLE, CSR_MCYCLEH, CSR_MEPC, CSR_MINSTRET, CSR_MINSTRETH, CSR_MSTATUS,
    CSR_SATP, CSR_SEPC, MSTATUS_FS_DIRTY, MSTATUS_FS_MASK, MSTATUS_MIE_BIT, MSTATUS_MPIE_BIT,
    MSTATUS_MPP_MASK, MSTATUS_MPP_SHIFT, MSTATUS_SIE_BIT, MSTATUS_SPIE_BIT, MSTATUS_SPP_BIT,
    MSTATUS_TSR, MSTATUS_TVM, MSTATUS_TW,
};
use crate::decode::Instruction;
use crate::mem::Memory;
use crate::mmu::AccessType;
use crate::trap::{Trap, TrapInfo};
use ieee_apsqrt::sqrt_accurate;
use rustc_apfloat::ieee::{Double, Quad, Single};
use rustc_apfloat::{Float, FloatConvert, Round, Status, StatusAnd};

/// Execute one already-decoded instruction. `pc` is the address of this
/// instruction (i.e. the value of PC before step() advanced it by the
/// instruction width).
pub fn execute<M: Memory>(
    hart: &mut Hart,
    mem: &mut M,
    inst: Instruction,
    pc: u32,
) -> Result<(), TrapInfo> {
    match inst {
        // R-type arithmetic
        Instruction::Add { rd, rs1, rs2 } => {
            hart.regs
                .set(rd, hart.regs.get(rs1).wrapping_add(hart.regs.get(rs2)));
        }
        Instruction::Sub { rd, rs1, rs2 } => {
            hart.regs
                .set(rd, hart.regs.get(rs1).wrapping_sub(hart.regs.get(rs2)));
        }
        Instruction::Sll { rd, rs1, rs2 } => {
            let shamt = hart.regs.get(rs2) & 0x1F;
            hart.regs.set(rd, hart.regs.get(rs1) << shamt);
        }
        Instruction::Slt { rd, rs1, rs2 } => {
            let val = if (hart.regs.get(rs1) as i32) < (hart.regs.get(rs2) as i32) {
                1
            } else {
                0
            };
            hart.regs.set(rd, val);
        }
        Instruction::Sltu { rd, rs1, rs2 } => {
            let val = if hart.regs.get(rs1) < hart.regs.get(rs2) {
                1
            } else {
                0
            };
            hart.regs.set(rd, val);
        }
        Instruction::Xor { rd, rs1, rs2 } => {
            hart.regs.set(rd, hart.regs.get(rs1) ^ hart.regs.get(rs2));
        }
        Instruction::Srl { rd, rs1, rs2 } => {
            let shamt = hart.regs.get(rs2) & 0x1F;
            hart.regs.set(rd, hart.regs.get(rs1) >> shamt);
        }
        Instruction::Sra { rd, rs1, rs2 } => {
            let shamt = hart.regs.get(rs2) & 0x1F;
            hart.regs
                .set(rd, ((hart.regs.get(rs1) as i32) >> shamt) as u32);
        }
        Instruction::Or { rd, rs1, rs2 } => {
            hart.regs.set(rd, hart.regs.get(rs1) | hart.regs.get(rs2));
        }
        Instruction::And { rd, rs1, rs2 } => {
            hart.regs.set(rd, hart.regs.get(rs1) & hart.regs.get(rs2));
        }

        // A extension — translate before any side effects (rd write, reservation set).
        // LR/SC/AMO require natural alignment (4 bytes for .W).
        Instruction::LrW { rd, rs1 } => {
            let va = hart.regs.get(rs1);
            if va & 0x3 != 0 {
                return Err(TrapInfo::new(Trap::LoadAddressMisaligned, va));
            }
            let val = hart.load32(mem, va)?;
            hart.regs.set(rd, val);
            hart.reservation = Some(va);
        }
        Instruction::ScW { rd, rs1, rs2 } => {
            let va = hart.regs.get(rs1);
            if va & 0x3 != 0 {
                return Err(TrapInfo::new(Trap::StoreAddressMisaligned, va));
            }
            // SC unconditionally clears the reservation, even when the store
            // itself faults — do it before the fallible store.
            let matched = hart.reservation == Some(va);
            hart.reservation = None;
            if matched {
                hart.store32(mem, va, hart.regs.get(rs2))?;
                hart.regs.set(rd, 0); // success
            } else {
                hart.regs.set(rd, 1); // failure
            }
        }
        Instruction::AmoswapW { rd, rs1, rs2 } => {
            let va = hart.regs.get(rs1);
            let rs2v = hart.regs.get(rs2);
            let old = amo_load_store(hart, mem, va, |_| rs2v)?;
            hart.regs.set(rd, old);
        }
        Instruction::AmoaddW { rd, rs1, rs2 } => {
            let va = hart.regs.get(rs1);
            let rs2v = hart.regs.get(rs2);
            let old = amo_load_store(hart, mem, va, |old| old.wrapping_add(rs2v))?;
            hart.regs.set(rd, old);
        }
        Instruction::AmoxorW { rd, rs1, rs2 } => {
            let va = hart.regs.get(rs1);
            let rs2v = hart.regs.get(rs2);
            let old = amo_load_store(hart, mem, va, |old| old ^ rs2v)?;
            hart.regs.set(rd, old);
        }
        Instruction::AmoandW { rd, rs1, rs2 } => {
            let va = hart.regs.get(rs1);
            let rs2v = hart.regs.get(rs2);
            let old = amo_load_store(hart, mem, va, |old| old & rs2v)?;
            hart.regs.set(rd, old);
        }
        Instruction::AmoorW { rd, rs1, rs2 } => {
            let va = hart.regs.get(rs1);
            let rs2v = hart.regs.get(rs2);
            let old = amo_load_store(hart, mem, va, |old| old | rs2v)?;
            hart.regs.set(rd, old);
        }
        Instruction::AmominW { rd, rs1, rs2 } => {
            let va = hart.regs.get(rs1);
            let rs2v = hart.regs.get(rs2);
            let old = amo_load_store(hart, mem, va, |old| {
                if (old as i32) < (rs2v as i32) {
                    old
                } else {
                    rs2v
                }
            })?;
            hart.regs.set(rd, old);
        }
        Instruction::AmomaxW { rd, rs1, rs2 } => {
            let va = hart.regs.get(rs1);
            let rs2v = hart.regs.get(rs2);
            let old = amo_load_store(hart, mem, va, |old| {
                if (old as i32) > (rs2v as i32) {
                    old
                } else {
                    rs2v
                }
            })?;
            hart.regs.set(rd, old);
        }
        Instruction::AmominuW { rd, rs1, rs2 } => {
            let va = hart.regs.get(rs1);
            let rs2v = hart.regs.get(rs2);
            let old = amo_load_store(hart, mem, va, |old| if old < rs2v { old } else { rs2v })?;
            hart.regs.set(rd, old);
        }
        Instruction::AmomaxuW { rd, rs1, rs2 } => {
            let va = hart.regs.get(rs1);
            let rs2v = hart.regs.get(rs2);
            let old = amo_load_store(hart, mem, va, |old| if old > rs2v { old } else { rs2v })?;
            hart.regs.set(rd, old);
        }

        // M extension
        Instruction::Mul { rd, rs1, rs2 } => {
            hart.regs
                .set(rd, hart.regs.get(rs1).wrapping_mul(hart.regs.get(rs2)));
        }
        Instruction::Mulh { rd, rs1, rs2 } => {
            let a = hart.regs.get(rs1) as i32 as i64;
            let b = hart.regs.get(rs2) as i32 as i64;
            hart.regs.set(rd, ((a * b) >> 32) as u32);
        }
        Instruction::Mulhsu { rd, rs1, rs2 } => {
            let a = hart.regs.get(rs1) as i32 as i64;
            let b = hart.regs.get(rs2) as u64 as i64;
            hart.regs.set(rd, ((a * b) >> 32) as u32);
        }
        Instruction::Mulhu { rd, rs1, rs2 } => {
            let a = hart.regs.get(rs1) as u64;
            let b = hart.regs.get(rs2) as u64;
            hart.regs.set(rd, ((a * b) >> 32) as u32);
        }
        Instruction::Div { rd, rs1, rs2 } => {
            let a = hart.regs.get(rs1) as i32;
            let b = hart.regs.get(rs2) as i32;
            let result = if b == 0 {
                -1i32 as u32
            } else if a == i32::MIN && b == -1 {
                a as u32
            } else {
                (a / b) as u32
            };
            hart.regs.set(rd, result);
        }
        Instruction::Divu { rd, rs1, rs2 } => {
            let a = hart.regs.get(rs1);
            let b = hart.regs.get(rs2);
            let result = a.checked_div(b).unwrap_or(u32::MAX);
            hart.regs.set(rd, result);
        }
        Instruction::Rem { rd, rs1, rs2 } => {
            let a = hart.regs.get(rs1) as i32;
            let b = hart.regs.get(rs2) as i32;
            let result = if b == 0 {
                a as u32
            } else if a == i32::MIN && b == -1 {
                0u32
            } else {
                (a % b) as u32
            };
            hart.regs.set(rd, result);
        }
        Instruction::Remu { rd, rs1, rs2 } => {
            let a = hart.regs.get(rs1);
            let b = hart.regs.get(rs2);
            let result = if b == 0 { a } else { a % b };
            hart.regs.set(rd, result);
        }

        // I-type arithmetic
        Instruction::Addi { rd, rs1, imm } => {
            hart.regs
                .set(rd, hart.regs.get(rs1).wrapping_add(imm as u32));
        }
        Instruction::Slti { rd, rs1, imm } => {
            let val = if (hart.regs.get(rs1) as i32) < imm {
                1
            } else {
                0
            };
            hart.regs.set(rd, val);
        }
        Instruction::Sltiu { rd, rs1, imm } => {
            // imm is sign-extended, then compared as unsigned
            let val = if hart.regs.get(rs1) < (imm as u32) {
                1
            } else {
                0
            };
            hart.regs.set(rd, val);
        }
        Instruction::Xori { rd, rs1, imm } => {
            hart.regs.set(rd, hart.regs.get(rs1) ^ (imm as u32));
        }
        Instruction::Ori { rd, rs1, imm } => {
            hart.regs.set(rd, hart.regs.get(rs1) | (imm as u32));
        }
        Instruction::Andi { rd, rs1, imm } => {
            hart.regs.set(rd, hart.regs.get(rs1) & (imm as u32));
        }
        Instruction::Slli { rd, rs1, shamt } => {
            hart.regs.set(rd, hart.regs.get(rs1) << shamt);
        }
        Instruction::Srli { rd, rs1, shamt } => {
            hart.regs.set(rd, hart.regs.get(rs1) >> shamt);
        }
        Instruction::Srai { rd, rs1, shamt } => {
            hart.regs
                .set(rd, ((hart.regs.get(rs1) as i32) >> shamt) as u32);
        }

        // Loads — translate, read, then write rd (no rd update on fault).
        Instruction::Lb { rd, rs1, imm } => {
            let va = hart.regs.get(rs1).wrapping_add(imm as u32);
            let val = hart.load8(mem, va)? as i8 as i32 as u32;
            hart.regs.set(rd, val);
        }
        Instruction::Lh { rd, rs1, imm } => {
            let va = hart.regs.get(rs1).wrapping_add(imm as u32);
            let val = hart.load16(mem, va)? as i16 as i32 as u32;
            hart.regs.set(rd, val);
        }
        Instruction::Lw { rd, rs1, imm } => {
            let va = hart.regs.get(rs1).wrapping_add(imm as u32);
            let val = hart.load32(mem, va)?;
            hart.regs.set(rd, val);
        }
        Instruction::Lbu { rd, rs1, imm } => {
            let va = hart.regs.get(rs1).wrapping_add(imm as u32);
            let val = hart.load8(mem, va)? as u32;
            hart.regs.set(rd, val);
        }
        Instruction::Lhu { rd, rs1, imm } => {
            let va = hart.regs.get(rs1).wrapping_add(imm as u32);
            let val = hart.load16(mem, va)? as u32;
            hart.regs.set(rd, val);
        }

        // Stores
        Instruction::Sb { rs1, rs2, imm } => {
            let va = hart.regs.get(rs1).wrapping_add(imm as u32);
            hart.store8(mem, va, hart.regs.get(rs2) as u8)?;
        }
        Instruction::Sh { rs1, rs2, imm } => {
            let va = hart.regs.get(rs1).wrapping_add(imm as u32);
            hart.store16(mem, va, hart.regs.get(rs2) as u16)?;
        }
        Instruction::Sw { rs1, rs2, imm } => {
            let va = hart.regs.get(rs1).wrapping_add(imm as u32);
            hart.store32(mem, va, hart.regs.get(rs2))?;
        }

        // Branches
        Instruction::Beq { rs1, rs2, imm } => {
            if hart.regs.get(rs1) == hart.regs.get(rs2) {
                let target = pc.wrapping_add(imm as u32);
                if target & 1 != 0 {
                    return Err(TrapInfo::new(Trap::InstructionAddressMisaligned, target));
                }
                hart.pc = target;
            }
        }
        Instruction::Bne { rs1, rs2, imm } => {
            if hart.regs.get(rs1) != hart.regs.get(rs2) {
                let target = pc.wrapping_add(imm as u32);
                if target & 1 != 0 {
                    return Err(TrapInfo::new(Trap::InstructionAddressMisaligned, target));
                }
                hart.pc = target;
            }
        }
        Instruction::Blt { rs1, rs2, imm } => {
            if (hart.regs.get(rs1) as i32) < (hart.regs.get(rs2) as i32) {
                let target = pc.wrapping_add(imm as u32);
                if target & 1 != 0 {
                    return Err(TrapInfo::new(Trap::InstructionAddressMisaligned, target));
                }
                hart.pc = target;
            }
        }
        Instruction::Bge { rs1, rs2, imm } => {
            if (hart.regs.get(rs1) as i32) >= (hart.regs.get(rs2) as i32) {
                let target = pc.wrapping_add(imm as u32);
                if target & 1 != 0 {
                    return Err(TrapInfo::new(Trap::InstructionAddressMisaligned, target));
                }
                hart.pc = target;
            }
        }
        Instruction::Bltu { rs1, rs2, imm } => {
            if hart.regs.get(rs1) < hart.regs.get(rs2) {
                let target = pc.wrapping_add(imm as u32);
                if target & 1 != 0 {
                    return Err(TrapInfo::new(Trap::InstructionAddressMisaligned, target));
                }
                hart.pc = target;
            }
        }
        Instruction::Bgeu { rs1, rs2, imm } => {
            if hart.regs.get(rs1) >= hart.regs.get(rs2) {
                let target = pc.wrapping_add(imm as u32);
                if target & 1 != 0 {
                    return Err(TrapInfo::new(Trap::InstructionAddressMisaligned, target));
                }
                hart.pc = target;
            }
        }

        // U-type
        Instruction::Lui { rd, imm } => {
            hart.regs.set(rd, imm);
        }
        Instruction::Auipc { rd, imm } => {
            hart.regs.set(rd, pc.wrapping_add(imm));
        }

        // Jumps
        Instruction::Jal { rd, imm } => {
            let target = pc.wrapping_add(imm as u32);
            if target & 1 != 0 {
                return Err(TrapInfo::new(Trap::InstructionAddressMisaligned, target));
            }
            hart.regs.set(rd, hart.pc); // link address (PC + instruction width)
            hart.pc = target;
        }
        Instruction::Jalr { rd, rs1, imm } => {
            let target = (hart.regs.get(rs1).wrapping_add(imm as u32)) & !1;
            hart.regs.set(rd, hart.pc); // link address (PC + instruction width)
            hart.pc = target;
        }

        // System
        Instruction::Ecall => {
            return Err(match hart.priv_mode {
                PRIV_U => Trap::EnvironmentCallFromUMode,
                PRIV_S => Trap::EnvironmentCallFromSMode,
                _ => Trap::EnvironmentCallFromMMode,
            }
            .into());
        }
        Instruction::Ebreak => {
            return Err(Trap::Breakpoint.into());
        }
        Instruction::Mret => {
            if hart.priv_mode < PRIV_M {
                return Err(Trap::IllegalInstruction.into());
            }
            hart.pc = hart.csrs.read_raw(CSR_MEPC);
            hart.priv_mode = hart.csrs.mstatus_trap_return(
                MSTATUS_MIE_BIT,
                MSTATUS_MPIE_BIT,
                MSTATUS_MPP_SHIFT,
                MSTATUS_MPP_MASK,
            );
        }
        Instruction::Sret => {
            // SRET requires at least S; mstatus.TSR=1 traps SRET in S-mode.
            let mstatus = hart.csrs.read_raw(CSR_MSTATUS);
            if hart.priv_mode < PRIV_S || (hart.priv_mode == PRIV_S && (mstatus & MSTATUS_TSR) != 0)
            {
                return Err(Trap::IllegalInstruction.into());
            }
            hart.pc = hart.csrs.read_raw(CSR_SEPC);
            hart.priv_mode = hart.csrs.mstatus_trap_return(
                MSTATUS_SIE_BIT,
                MSTATUS_SPIE_BIT,
                MSTATUS_SPP_BIT,
                1 << MSTATUS_SPP_BIT,
            );
        }
        Instruction::SfenceVma => {
            // U-mode always traps; S-mode traps when mstatus.TVM=1.
            let mstatus = hart.csrs.read_raw(CSR_MSTATUS);
            if hart.priv_mode == PRIV_U
                || (hart.priv_mode == PRIV_S && (mstatus & MSTATUS_TVM) != 0)
            {
                return Err(Trap::IllegalInstruction.into());
            }
            // No TLB to flush.
        }
        Instruction::Wfi => {
            // mstatus.TW=1 traps WFI when executed below M-mode.
            let mstatus = hart.csrs.read_raw(CSR_MSTATUS);
            if hart.priv_mode < PRIV_M && (mstatus & MSTATUS_TW) != 0 {
                return Err(Trap::IllegalInstruction.into());
            }
            // No-op — in a simple simulator, just continue
        }
        Instruction::Fence => {
            // No-op in single-hart, in-order simulator
        }

        // F extension — loads/stores
        Instruction::Flw { rd, rs1, imm } => {
            check_fs(hart)?;
            let va = hart.regs.get(rs1).wrapping_add(imm as u32);
            let val = hart.load32(mem, va)?;
            hart.fregs.set_f32(rd, val);
            mark_fs_dirty(hart);
        }
        Instruction::Fsw { rs1, rs2, imm } => {
            check_fs(hart)?;
            let va = hart.regs.get(rs1).wrapping_add(imm as u32);
            hart.store32(mem, va, hart.fregs.get(rs2) as u32)?;
        }

        // F extension — arithmetic
        Instruction::FaddS { rd, rs1, rs2, rm } => {
            check_fs(hart)?;
            let round = resolve_rm(hart, rm)?;
            let a = f32::from_bits(hart.fregs.get_f32(rs1));
            let b = f32::from_bits(hart.fregs.get_f32(rs2));
            let (r, flags) = f32_add(a, b, round);
            hart.fregs.set_f32(rd, r.to_bits());
            accrue_flags(hart, flags);
            mark_fs_dirty(hart);
        }
        Instruction::FsubS { rd, rs1, rs2, rm } => {
            check_fs(hart)?;
            let round = resolve_rm(hart, rm)?;
            let a = f32::from_bits(hart.fregs.get_f32(rs1));
            let b = f32::from_bits(hart.fregs.get_f32(rs2));
            let (r, flags) = f32_sub(a, b, round);
            hart.fregs.set_f32(rd, r.to_bits());
            accrue_flags(hart, flags);
            mark_fs_dirty(hart);
        }
        Instruction::FmulS { rd, rs1, rs2, rm } => {
            check_fs(hart)?;
            let round = resolve_rm(hart, rm)?;
            let a = f32::from_bits(hart.fregs.get_f32(rs1));
            let b = f32::from_bits(hart.fregs.get_f32(rs2));
            let (r, flags) = f32_mul(a, b, round);
            hart.fregs.set_f32(rd, r.to_bits());
            accrue_flags(hart, flags);
            mark_fs_dirty(hart);
        }
        Instruction::FdivS { rd, rs1, rs2, rm } => {
            check_fs(hart)?;
            let round = resolve_rm(hart, rm)?;
            let a = f32::from_bits(hart.fregs.get_f32(rs1));
            let b = f32::from_bits(hart.fregs.get_f32(rs2));
            let (r, flags) = f32_div(a, b, round);
            hart.fregs.set_f32(rd, r.to_bits());
            accrue_flags(hart, flags);
            mark_fs_dirty(hart);
        }
        Instruction::FsqrtS { rd, rs1, rm } => {
            check_fs(hart)?;
            let round = resolve_rm(hart, rm)?;
            let a = f32::from_bits(hart.fregs.get_f32(rs1));
            let (r, flags) = f32_sqrt(a, round);
            hart.fregs.set_f32(rd, r.to_bits());
            accrue_flags(hart, flags);
            mark_fs_dirty(hart);
        }

        // F extension — fused multiply-add
        Instruction::FmaddS {
            rd,
            rs1,
            rs2,
            rs3,
            rm,
        } => {
            check_fs(hart)?;
            let round = resolve_rm(hart, rm)?;
            let a = f32::from_bits(hart.fregs.get_f32(rs1));
            let b = f32::from_bits(hart.fregs.get_f32(rs2));
            let c = f32::from_bits(hart.fregs.get_f32(rs3));
            let (r, flags) = f32_fma(a, b, c, round);
            hart.fregs.set_f32(rd, r.to_bits());
            accrue_flags(hart, flags);
            mark_fs_dirty(hart);
        }
        Instruction::FmsubS {
            rd,
            rs1,
            rs2,
            rs3,
            rm,
        } => {
            check_fs(hart)?;
            let round = resolve_rm(hart, rm)?;
            let a = f32::from_bits(hart.fregs.get_f32(rs1));
            let b = f32::from_bits(hart.fregs.get_f32(rs2));
            let c = f32::from_bits(hart.fregs.get_f32(rs3));
            let (r, flags) = f32_fma(a, b, -c, round);
            hart.fregs.set_f32(rd, r.to_bits());
            accrue_flags(hart, flags);
            mark_fs_dirty(hart);
        }
        Instruction::FnmsubS {
            rd,
            rs1,
            rs2,
            rs3,
            rm,
        } => {
            check_fs(hart)?;
            let round = resolve_rm(hart, rm)?;
            let a = f32::from_bits(hart.fregs.get_f32(rs1));
            let b = f32::from_bits(hart.fregs.get_f32(rs2));
            let c = f32::from_bits(hart.fregs.get_f32(rs3));
            let (r, flags) = f32_fma(-a, b, c, round);
            hart.fregs.set_f32(rd, r.to_bits());
            accrue_flags(hart, flags);
            mark_fs_dirty(hart);
        }
        Instruction::FnmaddS {
            rd,
            rs1,
            rs2,
            rs3,
            rm,
        } => {
            check_fs(hart)?;
            let round = resolve_rm(hart, rm)?;
            let a = f32::from_bits(hart.fregs.get_f32(rs1));
            let b = f32::from_bits(hart.fregs.get_f32(rs2));
            let c = f32::from_bits(hart.fregs.get_f32(rs3));
            let (r, flags) = f32_fma(-a, b, -c, round);
            hart.fregs.set_f32(rd, r.to_bits());
            accrue_flags(hart, flags);
            mark_fs_dirty(hart);
        }

        // F extension — sign injection
        Instruction::FsgnjS { rd, rs1, rs2 } => {
            check_fs(hart)?;
            let a = hart.fregs.get_f32(rs1);
            let b = hart.fregs.get_f32(rs2);
            hart.fregs
                .set_f32(rd, (a & 0x7FFF_FFFF) | (b & 0x8000_0000));
            mark_fs_dirty(hart);
        }
        Instruction::FsgnjnS { rd, rs1, rs2 } => {
            check_fs(hart)?;
            let a = hart.fregs.get_f32(rs1);
            let b = hart.fregs.get_f32(rs2);
            hart.fregs
                .set_f32(rd, (a & 0x7FFF_FFFF) | (!b & 0x8000_0000));
            mark_fs_dirty(hart);
        }
        Instruction::FsgnjxS { rd, rs1, rs2 } => {
            check_fs(hart)?;
            let a = hart.fregs.get_f32(rs1);
            let b = hart.fregs.get_f32(rs2);
            hart.fregs.set_f32(rd, a ^ (b & 0x8000_0000));
            mark_fs_dirty(hart);
        }

        // F extension — min/max
        Instruction::FminS { rd, rs1, rs2 } => {
            check_fs(hart)?;
            let a = f32::from_bits(hart.fregs.get_f32(rs1));
            let b = f32::from_bits(hart.fregs.get_f32(rs2));
            let mut flags = 0u32;
            if is_snan_f32(a) || is_snan_f32(b) {
                flags |= NV;
            }
            let r = if a.is_nan() && b.is_nan() {
                f32::from_bits(0x7FC0_0000) // canonical NaN
            } else if a.is_nan() {
                b
            } else if b.is_nan() {
                a
            } else if a == 0.0 && b == 0.0 {
                // -0 < +0
                if a.is_sign_negative() {
                    a
                } else {
                    b
                }
            } else if a < b {
                a
            } else {
                b
            };
            hart.fregs.set_f32(rd, r.to_bits());
            accrue_flags(hart, flags);
            mark_fs_dirty(hart);
        }
        Instruction::FmaxS { rd, rs1, rs2 } => {
            check_fs(hart)?;
            let a = f32::from_bits(hart.fregs.get_f32(rs1));
            let b = f32::from_bits(hart.fregs.get_f32(rs2));
            let mut flags = 0u32;
            if is_snan_f32(a) || is_snan_f32(b) {
                flags |= NV;
            }
            let r = if a.is_nan() && b.is_nan() {
                f32::from_bits(0x7FC0_0000)
            } else if a.is_nan() {
                b
            } else if b.is_nan() {
                a
            } else if a == 0.0 && b == 0.0 {
                if a.is_sign_positive() {
                    a
                } else {
                    b
                }
            } else if a > b {
                a
            } else {
                b
            };
            hart.fregs.set_f32(rd, r.to_bits());
            accrue_flags(hart, flags);
            mark_fs_dirty(hart);
        }

        // F extension — compare (result to integer rd)
        Instruction::FeqS { rd, rs1, rs2 } => {
            check_fs(hart)?;
            let a = f32::from_bits(hart.fregs.get_f32(rs1));
            let b = f32::from_bits(hart.fregs.get_f32(rs2));
            let mut flags = 0u32;
            if is_snan_f32(a) || is_snan_f32(b) {
                flags |= NV;
            }
            let result = if a.is_nan() || b.is_nan() {
                0u32
            } else if a == b {
                1
            } else {
                0
            };
            hart.regs.set(rd, result);
            accrue_flags(hart, flags);
        }
        Instruction::FltS { rd, rs1, rs2 } => {
            check_fs(hart)?;
            let a = f32::from_bits(hart.fregs.get_f32(rs1));
            let b = f32::from_bits(hart.fregs.get_f32(rs2));
            let mut flags = 0u32;
            if a.is_nan() || b.is_nan() {
                flags |= NV;
            }
            let result = if a.is_nan() || b.is_nan() {
                0u32
            } else if a < b {
                1
            } else {
                0
            };
            hart.regs.set(rd, result);
            accrue_flags(hart, flags);
        }
        Instruction::FleS { rd, rs1, rs2 } => {
            check_fs(hart)?;
            let a = f32::from_bits(hart.fregs.get_f32(rs1));
            let b = f32::from_bits(hart.fregs.get_f32(rs2));
            let mut flags = 0u32;
            if a.is_nan() || b.is_nan() {
                flags |= NV;
            }
            let result = if a.is_nan() || b.is_nan() {
                0u32
            } else if a <= b {
                1
            } else {
                0
            };
            hart.regs.set(rd, result);
            accrue_flags(hart, flags);
        }

        // F extension — classify
        Instruction::FclassS { rd, rs1 } => {
            check_fs(hart)?;
            let v = f32::from_bits(hart.fregs.get_f32(rs1));
            hart.regs.set(rd, classify_f32(v));
        }

        // F extension — convert float → int
        Instruction::FcvtWS { rd, rs1, rm } => {
            check_fs(hart)?;
            let round = resolve_rm(hart, rm)?;
            let a = Single::from_bits(hart.fregs.get_f32(rs1) as u128);
            let (result, flags) = float_to_int(a, round, true);
            hart.regs.set(rd, result);
            accrue_flags(hart, flags);
        }
        Instruction::FcvtWuS { rd, rs1, rm } => {
            check_fs(hart)?;
            let round = resolve_rm(hart, rm)?;
            let a = Single::from_bits(hart.fregs.get_f32(rs1) as u128);
            let (result, flags) = float_to_int(a, round, false);
            hart.regs.set(rd, result);
            accrue_flags(hart, flags);
        }

        // F extension — convert int → float
        Instruction::FcvtSW { rd, rs1, rm } => {
            check_fs(hart)?;
            let round = resolve_rm(hart, rm)?;
            let i = hart.regs.get(rs1) as i32;
            let (r, flags) = single_result(Single::from_i128_r(i as i128, round));
            hart.fregs.set_f32(rd, r.to_bits());
            accrue_flags(hart, flags);
            mark_fs_dirty(hart);
        }
        Instruction::FcvtSWu { rd, rs1, rm } => {
            check_fs(hart)?;
            let round = resolve_rm(hart, rm)?;
            let u = hart.regs.get(rs1);
            let (r, flags) = single_result(Single::from_u128_r(u as u128, round));
            hart.fregs.set_f32(rd, r.to_bits());
            accrue_flags(hart, flags);
            mark_fs_dirty(hart);
        }

        // F extension — move/reinterpret
        Instruction::FmvXW { rd, rs1 } => {
            check_fs(hart)?;
            hart.regs.set(rd, hart.fregs.get(rs1) as u32);
        }
        Instruction::FmvWX { rd, rs1 } => {
            check_fs(hart)?;
            hart.fregs.set_f32(rd, hart.regs.get(rs1));
            mark_fs_dirty(hart);
        }

        // F/D — convert between S and D
        Instruction::FcvtSD { rd, rs1, rm } => {
            check_fs(hart)?;
            let round = resolve_rm(hart, rm)?;
            let d = Double::from_bits(hart.fregs.get(rs1) as u128);
            let (r, flags) = single_result(with_overflow(d.convert_r(round, &mut false), || d));
            hart.fregs.set_f32(rd, r.to_bits());
            accrue_flags(hart, flags);
            mark_fs_dirty(hart);
        }
        Instruction::FcvtDS { rd, rs1, rm } => {
            check_fs(hart)?;
            let round = resolve_rm(hart, rm)?;
            let s = Single::from_bits(hart.fregs.get_f32(rs1) as u128);
            let (r, flags) = double_result(s.convert_r(round, &mut false));
            hart.fregs.set(rd, r.to_bits());
            accrue_flags(hart, flags);
            mark_fs_dirty(hart);
        }

        // D extension — loads/stores
        Instruction::Fld { rd, rs1, imm } => {
            check_fs(hart)?;
            let va = hart.regs.get(rs1).wrapping_add(imm as u32);
            let val = hart.load64(mem, va)?;
            hart.fregs.set(rd, val);
            mark_fs_dirty(hart);
        }
        Instruction::Fsd { rs1, rs2, imm } => {
            check_fs(hart)?;
            let va = hart.regs.get(rs1).wrapping_add(imm as u32);
            hart.store64(mem, va, hart.fregs.get(rs2))?;
        }

        // D extension — arithmetic
        Instruction::FaddD { rd, rs1, rs2, rm } => {
            check_fs(hart)?;
            let round = resolve_rm(hart, rm)?;
            let a = f64::from_bits(hart.fregs.get(rs1));
            let b = f64::from_bits(hart.fregs.get(rs2));
            let (r, flags) = f64_add(a, b, round);
            hart.fregs.set(rd, r.to_bits());
            accrue_flags(hart, flags);
            mark_fs_dirty(hart);
        }
        Instruction::FsubD { rd, rs1, rs2, rm } => {
            check_fs(hart)?;
            let round = resolve_rm(hart, rm)?;
            let a = f64::from_bits(hart.fregs.get(rs1));
            let b = f64::from_bits(hart.fregs.get(rs2));
            let (r, flags) = f64_sub(a, b, round);
            hart.fregs.set(rd, r.to_bits());
            accrue_flags(hart, flags);
            mark_fs_dirty(hart);
        }
        Instruction::FmulD { rd, rs1, rs2, rm } => {
            check_fs(hart)?;
            let round = resolve_rm(hart, rm)?;
            let a = f64::from_bits(hart.fregs.get(rs1));
            let b = f64::from_bits(hart.fregs.get(rs2));
            let (r, flags) = f64_mul(a, b, round);
            hart.fregs.set(rd, r.to_bits());
            accrue_flags(hart, flags);
            mark_fs_dirty(hart);
        }
        Instruction::FdivD { rd, rs1, rs2, rm } => {
            check_fs(hart)?;
            let round = resolve_rm(hart, rm)?;
            let a = f64::from_bits(hart.fregs.get(rs1));
            let b = f64::from_bits(hart.fregs.get(rs2));
            let (r, flags) = f64_div(a, b, round);
            hart.fregs.set(rd, r.to_bits());
            accrue_flags(hart, flags);
            mark_fs_dirty(hart);
        }
        Instruction::FsqrtD { rd, rs1, rm } => {
            check_fs(hart)?;
            let round = resolve_rm(hart, rm)?;
            let a = f64::from_bits(hart.fregs.get(rs1));
            let (r, flags) = f64_sqrt(a, round);
            hart.fregs.set(rd, r.to_bits());
            accrue_flags(hart, flags);
            mark_fs_dirty(hart);
        }

        // D extension — fused multiply-add
        Instruction::FmaddD {
            rd,
            rs1,
            rs2,
            rs3,
            rm,
        } => {
            check_fs(hart)?;
            let round = resolve_rm(hart, rm)?;
            let a = f64::from_bits(hart.fregs.get(rs1));
            let b = f64::from_bits(hart.fregs.get(rs2));
            let c = f64::from_bits(hart.fregs.get(rs3));
            let (r, flags) = f64_fma(a, b, c, round);
            hart.fregs.set(rd, r.to_bits());
            accrue_flags(hart, flags);
            mark_fs_dirty(hart);
        }
        Instruction::FmsubD {
            rd,
            rs1,
            rs2,
            rs3,
            rm,
        } => {
            check_fs(hart)?;
            let round = resolve_rm(hart, rm)?;
            let a = f64::from_bits(hart.fregs.get(rs1));
            let b = f64::from_bits(hart.fregs.get(rs2));
            let c = f64::from_bits(hart.fregs.get(rs3));
            let (r, flags) = f64_fma(a, b, -c, round);
            hart.fregs.set(rd, r.to_bits());
            accrue_flags(hart, flags);
            mark_fs_dirty(hart);
        }
        Instruction::FnmsubD {
            rd,
            rs1,
            rs2,
            rs3,
            rm,
        } => {
            check_fs(hart)?;
            let round = resolve_rm(hart, rm)?;
            let a = f64::from_bits(hart.fregs.get(rs1));
            let b = f64::from_bits(hart.fregs.get(rs2));
            let c = f64::from_bits(hart.fregs.get(rs3));
            let (r, flags) = f64_fma(-a, b, c, round);
            hart.fregs.set(rd, r.to_bits());
            accrue_flags(hart, flags);
            mark_fs_dirty(hart);
        }
        Instruction::FnmaddD {
            rd,
            rs1,
            rs2,
            rs3,
            rm,
        } => {
            check_fs(hart)?;
            let round = resolve_rm(hart, rm)?;
            let a = f64::from_bits(hart.fregs.get(rs1));
            let b = f64::from_bits(hart.fregs.get(rs2));
            let c = f64::from_bits(hart.fregs.get(rs3));
            let (r, flags) = f64_fma(-a, b, -c, round);
            hart.fregs.set(rd, r.to_bits());
            accrue_flags(hart, flags);
            mark_fs_dirty(hart);
        }

        // D extension — sign injection
        Instruction::FsgnjD { rd, rs1, rs2 } => {
            check_fs(hart)?;
            let a = hart.fregs.get(rs1);
            let b = hart.fregs.get(rs2);
            hart.fregs.set(
                rd,
                (a & 0x7FFF_FFFF_FFFF_FFFF) | (b & 0x8000_0000_0000_0000),
            );
            mark_fs_dirty(hart);
        }
        Instruction::FsgnjnD { rd, rs1, rs2 } => {
            check_fs(hart)?;
            let a = hart.fregs.get(rs1);
            let b = hart.fregs.get(rs2);
            hart.fregs.set(
                rd,
                (a & 0x7FFF_FFFF_FFFF_FFFF) | (!b & 0x8000_0000_0000_0000),
            );
            mark_fs_dirty(hart);
        }
        Instruction::FsgnjxD { rd, rs1, rs2 } => {
            check_fs(hart)?;
            let a = hart.fregs.get(rs1);
            let b = hart.fregs.get(rs2);
            hart.fregs.set(rd, a ^ (b & 0x8000_0000_0000_0000));
            mark_fs_dirty(hart);
        }

        // D extension — min/max
        Instruction::FminD { rd, rs1, rs2 } => {
            check_fs(hart)?;
            let a = f64::from_bits(hart.fregs.get(rs1));
            let b = f64::from_bits(hart.fregs.get(rs2));
            let mut flags = 0u32;
            if is_snan_f64(a) || is_snan_f64(b) {
                flags |= NV;
            }
            let r = if a.is_nan() && b.is_nan() {
                f64::from_bits(0x7FF8_0000_0000_0000)
            } else if a.is_nan() {
                b
            } else if b.is_nan() {
                a
            } else if a == 0.0 && b == 0.0 {
                if a.is_sign_negative() {
                    a
                } else {
                    b
                }
            } else if a < b {
                a
            } else {
                b
            };
            hart.fregs.set(rd, r.to_bits());
            accrue_flags(hart, flags);
            mark_fs_dirty(hart);
        }
        Instruction::FmaxD { rd, rs1, rs2 } => {
            check_fs(hart)?;
            let a = f64::from_bits(hart.fregs.get(rs1));
            let b = f64::from_bits(hart.fregs.get(rs2));
            let mut flags = 0u32;
            if is_snan_f64(a) || is_snan_f64(b) {
                flags |= NV;
            }
            let r = if a.is_nan() && b.is_nan() {
                f64::from_bits(0x7FF8_0000_0000_0000)
            } else if a.is_nan() {
                b
            } else if b.is_nan() {
                a
            } else if a == 0.0 && b == 0.0 {
                if a.is_sign_positive() {
                    a
                } else {
                    b
                }
            } else if a > b {
                a
            } else {
                b
            };
            hart.fregs.set(rd, r.to_bits());
            accrue_flags(hart, flags);
            mark_fs_dirty(hart);
        }

        // D extension — compare (result to integer rd)
        Instruction::FeqD { rd, rs1, rs2 } => {
            check_fs(hart)?;
            let a = f64::from_bits(hart.fregs.get(rs1));
            let b = f64::from_bits(hart.fregs.get(rs2));
            let mut flags = 0u32;
            if is_snan_f64(a) || is_snan_f64(b) {
                flags |= NV;
            }
            let result = if a.is_nan() || b.is_nan() {
                0u32
            } else if a == b {
                1
            } else {
                0
            };
            hart.regs.set(rd, result);
            accrue_flags(hart, flags);
        }
        Instruction::FltD { rd, rs1, rs2 } => {
            check_fs(hart)?;
            let a = f64::from_bits(hart.fregs.get(rs1));
            let b = f64::from_bits(hart.fregs.get(rs2));
            let mut flags = 0u32;
            if a.is_nan() || b.is_nan() {
                flags |= NV;
            }
            let result = if a.is_nan() || b.is_nan() {
                0u32
            } else if a < b {
                1
            } else {
                0
            };
            hart.regs.set(rd, result);
            accrue_flags(hart, flags);
        }
        Instruction::FleD { rd, rs1, rs2 } => {
            check_fs(hart)?;
            let a = f64::from_bits(hart.fregs.get(rs1));
            let b = f64::from_bits(hart.fregs.get(rs2));
            let mut flags = 0u32;
            if a.is_nan() || b.is_nan() {
                flags |= NV;
            }
            let result = if a.is_nan() || b.is_nan() {
                0u32
            } else if a <= b {
                1
            } else {
                0
            };
            hart.regs.set(rd, result);
            accrue_flags(hart, flags);
        }

        // D extension — classify
        Instruction::FclassD { rd, rs1 } => {
            check_fs(hart)?;
            let v = f64::from_bits(hart.fregs.get(rs1));
            hart.regs.set(rd, classify_f64(v));
        }

        // D extension — convert double → int
        Instruction::FcvtWD { rd, rs1, rm } => {
            check_fs(hart)?;
            let round = resolve_rm(hart, rm)?;
            let a = Double::from_bits(hart.fregs.get(rs1) as u128);
            let (result, flags) = float_to_int(a, round, true);
            hart.regs.set(rd, result);
            accrue_flags(hart, flags);
        }
        Instruction::FcvtWuD { rd, rs1, rm } => {
            check_fs(hart)?;
            let round = resolve_rm(hart, rm)?;
            let a = Double::from_bits(hart.fregs.get(rs1) as u128);
            let (result, flags) = float_to_int(a, round, false);
            hart.regs.set(rd, result);
            accrue_flags(hart, flags);
        }

        // D extension — convert int → double (always exact for 32-bit ints)
        Instruction::FcvtDW { rd, rs1, rm } => {
            check_fs(hart)?;
            let round = resolve_rm(hart, rm)?;
            let i = hart.regs.get(rs1) as i32;
            let (r, flags) = double_result(Double::from_i128_r(i as i128, round));
            hart.fregs.set(rd, r.to_bits());
            accrue_flags(hart, flags);
            mark_fs_dirty(hart);
        }
        Instruction::FcvtDWu { rd, rs1, rm } => {
            check_fs(hart)?;
            let round = resolve_rm(hart, rm)?;
            let u = hart.regs.get(rs1);
            let (r, flags) = double_result(Double::from_u128_r(u as u128, round));
            hart.fregs.set(rd, r.to_bits());
            accrue_flags(hart, flags);
            mark_fs_dirty(hart);
        }

        // CSR instructions
        Instruction::Csrrw { rd, rs1, csr } => {
            tvm_check(hart, csr)?;
            let old = hart
                .csrs
                .read(csr, hart.cycle, hart.instret, hart.mtime, hart.priv_mode)?;
            let val = hart.regs.get(rs1);
            csr_write(hart, csr, val)?;
            hart.regs.set(rd, old);
        }
        Instruction::Csrrs { rd, rs1, csr } => {
            tvm_check(hart, csr)?;
            let old = hart
                .csrs
                .read(csr, hart.cycle, hart.instret, hart.mtime, hart.priv_mode)?;
            if rs1 != 0 {
                csr_write(hart, csr, old | hart.regs.get(rs1))?;
            }
            hart.regs.set(rd, old);
        }
        Instruction::Csrrc { rd, rs1, csr } => {
            tvm_check(hart, csr)?;
            let old = hart
                .csrs
                .read(csr, hart.cycle, hart.instret, hart.mtime, hart.priv_mode)?;
            if rs1 != 0 {
                csr_write(hart, csr, old & !hart.regs.get(rs1))?;
            }
            hart.regs.set(rd, old);
        }
        Instruction::Csrrwi { rd, uimm, csr } => {
            tvm_check(hart, csr)?;
            let old = hart
                .csrs
                .read(csr, hart.cycle, hart.instret, hart.mtime, hart.priv_mode)?;
            csr_write(hart, csr, uimm as u32)?;
            hart.regs.set(rd, old);
        }
        Instruction::Csrrsi { rd, uimm, csr } => {
            tvm_check(hart, csr)?;
            let old = hart
                .csrs
                .read(csr, hart.cycle, hart.instret, hart.mtime, hart.priv_mode)?;
            if uimm != 0 {
                csr_write(hart, csr, old | (uimm as u32))?;
            }
            hart.regs.set(rd, old);
        }
        Instruction::Csrrci { rd, uimm, csr } => {
            tvm_check(hart, csr)?;
            let old = hart
                .csrs
                .read(csr, hart.cycle, hart.instret, hart.mtime, hart.priv_mode)?;
            if uimm != 0 {
                csr_write(hart, csr, old & !(uimm as u32))?;
            }
            hart.regs.set(rd, old);
        }
    }

    Ok(())
}

/// CSR write with mcycle/minstret alias handling. Writes to those CSRs update
/// `hart.cycle`/`hart.instret` directly and mark the counter as written so the
/// implicit post-retire bump is skipped this step.
fn csr_write(hart: &mut Hart, csr: u16, val: u32) -> Result<(), Trap> {
    hart.csrs.write(csr, val, hart.priv_mode)?;
    match csr {
        CSR_MCYCLE => {
            hart.cycle = (hart.cycle & 0xFFFF_FFFF_0000_0000) | (val as u64);
            hart.counter_written |= COUNTER_WRITTEN_CYCLE;
        }
        CSR_MCYCLEH => {
            hart.cycle = (hart.cycle & 0x0000_0000_FFFF_FFFF) | ((val as u64) << 32);
            hart.counter_written |= COUNTER_WRITTEN_CYCLE;
        }
        CSR_MINSTRET => {
            hart.instret = (hart.instret & 0xFFFF_FFFF_0000_0000) | (val as u64);
            hart.counter_written |= COUNTER_WRITTEN_INSTRET;
        }
        CSR_MINSTRETH => {
            hart.instret = (hart.instret & 0x0000_0000_FFFF_FFFF) | ((val as u64) << 32);
            hart.counter_written |= COUNTER_WRITTEN_INSTRET;
        }
        _ => {}
    }
    Ok(())
}

/// mstatus.TVM=1 traps S-mode accesses to satp as IllegalInstruction.
fn tvm_check(hart: &Hart, csr: u16) -> Result<(), TrapInfo> {
    if csr == CSR_SATP && hart.priv_mode == PRIV_S {
        let mstatus = hart.csrs.read_raw(CSR_MSTATUS);
        if mstatus & MSTATUS_TVM != 0 {
            return Err(Trap::IllegalInstruction.into());
        }
    }
    Ok(())
}

// IEEE 754 exception flag bits for fflags / fcsr.
const NV: u32 = 1 << 4; // invalid operation
const DZ: u32 = 1 << 3; // divide by zero
const OF: u32 = 1 << 2; // overflow
const UF: u32 = 1 << 1; // underflow
const NX: u32 = 1 << 0; // inexact

fn mark_fs_dirty(hart: &mut Hart) {
    let ms = hart.csrs.read_raw(CSR_MSTATUS);
    hart.csrs
        .write_raw(CSR_MSTATUS, (ms & !MSTATUS_FS_MASK) | MSTATUS_FS_DIRTY);
}

fn check_fs(hart: &Hart) -> Result<(), TrapInfo> {
    if hart.csrs.read_raw(CSR_MSTATUS) & MSTATUS_FS_MASK == 0 {
        return Err(Trap::IllegalInstruction.into());
    }
    Ok(())
}

fn accrue_flags(hart: &mut Hart, flags: u32) {
    let fcsr = hart.csrs.read_raw(CSR_FCSR);
    if fcsr | flags != fcsr {
        hart.csrs.write_raw(CSR_FCSR, fcsr | flags);
        mark_fs_dirty(hart);
    }
}

fn resolve_rm(hart: &Hart, rm: u8) -> Result<Round, TrapInfo> {
    let effective = if rm == 7 {
        (hart.csrs.read_raw(CSR_FCSR) >> 5) as u8 & 0x7
    } else {
        rm
    };
    match effective {
        0 => Ok(Round::NearestTiesToEven),
        1 => Ok(Round::TowardZero),
        2 => Ok(Round::TowardNegative),
        3 => Ok(Round::TowardPositive),
        4 => Ok(Round::NearestTiesToAway),
        _ => Err(Trap::IllegalInstruction.into()),
    }
}

fn is_snan_f32(v: f32) -> bool {
    let b = v.to_bits();
    (b & 0x7F80_0000) == 0x7F80_0000 && (b & 0x007F_FFFF) != 0 && (b & 0x0040_0000) == 0
}

const CANONICAL_NAN_F32: f32 = f32::from_bits(0x7FC0_0000);
const CANONICAL_NAN_F64: f64 = f64::from_bits(0x7FF8_0000_0000_0000);

fn canonicalize_f32(v: f32) -> f32 {
    if v.is_nan() {
        CANONICAL_NAN_F32
    } else {
        v
    }
}

fn canonicalize_f64(v: f64) -> f64 {
    if v.is_nan() {
        CANONICAL_NAN_F64
    } else {
        v
    }
}

fn classify_f32(v: f32) -> u32 {
    let b = v.to_bits();
    let sign = b >> 31;
    let exp = (b >> 23) & 0xFF;
    let frac = b & 0x007F_FFFF;

    if exp == 0xFF {
        if frac == 0 {
            if sign != 0 {
                1 << 0
            } else {
                1 << 7
            } // ±inf
        } else if frac & 0x0040_0000 != 0 {
            1 << 9 // quiet NaN
        } else {
            1 << 8 // signaling NaN
        }
    } else if exp == 0 {
        if frac == 0 {
            if sign != 0 {
                1 << 3
            } else {
                1 << 4
            } // ±zero
        } else if sign != 0 {
            1 << 2 // negative subnormal
        } else {
            1 << 5 // positive subnormal
        }
    } else if sign != 0 {
        1 << 1 // negative normal
    } else {
        1 << 6 // positive normal
    }
}

fn status_flags(status: Status) -> u32 {
    let mut flags = 0;
    for (exception, flag) in [
        (Status::INVALID_OP, NV),
        (Status::DIV_BY_ZERO, DZ),
        (Status::OVERFLOW, OF),
        (Status::UNDERFLOW, UF),
        (Status::INEXACT, NX),
    ] {
        if status.contains(exception) {
            flags |= flag;
        }
    }
    flags
}

fn single_result(result: StatusAnd<Single>) -> (f32, u32) {
    (
        canonicalize_f32(f32::from_bits(result.value.to_bits() as u32)),
        status_flags(result.status),
    )
}

fn double_result(result: StatusAnd<Double>) -> (f64, u32) {
    (
        canonicalize_f64(f64::from_bits(result.value.to_bits() as u64)),
        status_flags(result.status),
    )
}

fn float_to_int<F: Float>(a: F, round: Round, signed: bool) -> (u32, u32) {
    if a.is_nan() {
        return (if signed { i32::MAX as u32 } else { u32::MAX }, NV);
    }
    let result = if signed {
        a.to_i128_r(32, round, &mut false).map(|v| v as u32)
    } else {
        a.to_u128_r(32, round, &mut false).map(|v| v as u32)
    };
    (result.value, status_flags(result.status))
}

fn with_overflow<F: Float, W: Float>(
    mut result: StatusAnd<F>,
    wide: impl FnOnce() -> W,
) -> StatusAnd<F> {
    // APFloat omits OVERFLOW when directed rounding saturates to a finite value.
    if result.value.is_largest()
        && result.status.contains(Status::INEXACT)
        && !result.status.contains(Status::OVERFLOW)
        && wide().ilogb() > F::MAX_EXP
    {
        result.status |= Status::OVERFLOW;
    }
    result
}

fn float_binary<F: Float + FloatConvert<W>, W: Float>(
    a: F,
    b: F,
    round: Round,
    op: fn(F, F, Round) -> StatusAnd<F>,
    wide_op: fn(W, W, Round) -> StatusAnd<W>,
) -> StatusAnd<F> {
    with_overflow(op(a, b, round), || {
        let a = a.convert(&mut false).value;
        let b = b.convert(&mut false).value;
        wide_op(a, b, Round::TowardZero).value
    })
}

fn float_fma<F: Float + FloatConvert<W>, W: Float>(a: F, b: F, c: F, round: Round) -> StatusAnd<F> {
    with_overflow(a.mul_add_r(b, c, round), || {
        let a: W = a.convert(&mut false).value;
        let b = b.convert(&mut false).value;
        let c = c.convert(&mut false).value;
        a.mul_add_r(b, c, Round::TowardZero).value
    })
}

fn f32_add(a: f32, b: f32, round: Round) -> (f32, u32) {
    single_result(float_binary(
        Single::from_bits(a.to_bits() as u128),
        Single::from_bits(b.to_bits() as u128),
        round,
        Single::add_r,
        Double::add_r,
    ))
}

fn f32_sub(a: f32, b: f32, round: Round) -> (f32, u32) {
    single_result(float_binary(
        Single::from_bits(a.to_bits() as u128),
        Single::from_bits(b.to_bits() as u128),
        round,
        Single::sub_r,
        Double::sub_r,
    ))
}

fn f32_mul(a: f32, b: f32, round: Round) -> (f32, u32) {
    single_result(float_binary(
        Single::from_bits(a.to_bits() as u128),
        Single::from_bits(b.to_bits() as u128),
        round,
        Single::mul_r,
        Double::mul_r,
    ))
}

fn f32_div(a: f32, b: f32, round: Round) -> (f32, u32) {
    single_result(float_binary(
        Single::from_bits(a.to_bits() as u128),
        Single::from_bits(b.to_bits() as u128),
        round,
        Single::div_r,
        Double::div_r,
    ))
}

fn f32_sqrt(a: f32, round: Round) -> (f32, u32) {
    let (result, _) = sqrt_accurate(a.to_bits(), round);
    (
        canonicalize_f32(f32::from_bits(result.value)),
        status_flags(result.status),
    )
}

fn f32_fma(a: f32, b: f32, c: f32, round: Round) -> (f32, u32) {
    single_result(float_fma::<Single, Double>(
        Single::from_bits(a.to_bits() as u128),
        Single::from_bits(b.to_bits() as u128),
        Single::from_bits(c.to_bits() as u128),
        round,
    ))
}

fn is_snan_f64(v: f64) -> bool {
    let b = v.to_bits();
    (b & 0x7FF0_0000_0000_0000) == 0x7FF0_0000_0000_0000
        && (b & 0x000F_FFFF_FFFF_FFFF) != 0
        && (b & 0x0008_0000_0000_0000) == 0
}

fn classify_f64(v: f64) -> u32 {
    let b = v.to_bits();
    let sign = b >> 63;
    let exp = (b >> 52) & 0x7FF;
    let frac = b & 0x000F_FFFF_FFFF_FFFF;

    if exp == 0x7FF {
        if frac == 0 {
            if sign != 0 {
                1 << 0
            } else {
                1 << 7
            }
        } else if frac & 0x0008_0000_0000_0000 != 0 {
            1 << 9
        } else {
            1 << 8
        }
    } else if exp == 0 {
        if frac == 0 {
            if sign != 0 {
                1 << 3
            } else {
                1 << 4
            }
        } else if sign != 0 {
            1 << 2
        } else {
            1 << 5
        }
    } else if sign != 0 {
        1 << 1
    } else {
        1 << 6
    }
}

fn f64_add(a: f64, b: f64, round: Round) -> (f64, u32) {
    double_result(float_binary(
        Double::from_bits(a.to_bits() as u128),
        Double::from_bits(b.to_bits() as u128),
        round,
        Double::add_r,
        Quad::add_r,
    ))
}

fn f64_sub(a: f64, b: f64, round: Round) -> (f64, u32) {
    double_result(float_binary(
        Double::from_bits(a.to_bits() as u128),
        Double::from_bits(b.to_bits() as u128),
        round,
        Double::sub_r,
        Quad::sub_r,
    ))
}

fn f64_mul(a: f64, b: f64, round: Round) -> (f64, u32) {
    double_result(float_binary(
        Double::from_bits(a.to_bits() as u128),
        Double::from_bits(b.to_bits() as u128),
        round,
        Double::mul_r,
        Quad::mul_r,
    ))
}

fn f64_div(a: f64, b: f64, round: Round) -> (f64, u32) {
    double_result(float_binary(
        Double::from_bits(a.to_bits() as u128),
        Double::from_bits(b.to_bits() as u128),
        round,
        Double::div_r,
        Quad::div_r,
    ))
}

fn f64_sqrt(a: f64, round: Round) -> (f64, u32) {
    let (result, _) = sqrt_accurate(a.to_bits(), round);
    (
        canonicalize_f64(f64::from_bits(result.value)),
        status_flags(result.status),
    )
}

fn f64_fma(a: f64, b: f64, c: f64, round: Round) -> (f64, u32) {
    double_result(float_fma::<Double, Quad>(
        Double::from_bits(a.to_bits() as u128),
        Double::from_bits(b.to_bits() as u128),
        Double::from_bits(c.to_bits() as u128),
        round,
    ))
}

/// AMO helper: translate twice (Load then Store), read, compute new value, write.
/// Both translations happen up front so that a D-bit fault on the store side is
/// raised before any architectural side effects. AMOs require 4-byte alignment.
fn amo_load_store<F, M: Memory>(
    hart: &mut Hart,
    mem: &mut M,
    va: u32,
    op: F,
) -> Result<u32, TrapInfo>
where
    F: FnOnce(u32) -> u32,
{
    if va & 0x3 != 0 {
        return Err(TrapInfo::new(Trap::StoreAddressMisaligned, va));
    }
    hart.reservation = None;
    let pa_load = hart
        .translate_sized(mem, va, AccessType::Load, 4)
        .map_err(|error| {
            let cause = if error.cause == Trap::LoadPageFault.cause_code() {
                Trap::StorePageFault
            } else {
                Trap::StoreAccessFault
            };
            TrapInfo::new(cause, va)
        })?;
    let pa_store = hart.translate_sized(mem, va, AccessType::Store, 4)?;
    let old = mem
        .read32(pa_load)
        .map_err(|_| TrapInfo::new(Trap::StoreAccessFault, va))?;
    let new = op(old);
    mem.write32(pa_store, new)
        .map_err(|_| TrapInfo::new(Trap::StoreAccessFault, va))?;
    Ok(old)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct EmptyMemory;
    impl Memory for EmptyMemory {
        fn read8(&self, _: u32) -> Result<u8, Trap> {
            unreachable!()
        }
        fn read16(&self, _: u32) -> Result<u16, Trap> {
            unreachable!()
        }
        fn read32(&self, _: u32) -> Result<u32, Trap> {
            unreachable!()
        }
        fn write8(&mut self, _: u32, _: u8) -> Result<(), Trap> {
            unreachable!()
        }
        fn write16(&mut self, _: u32, _: u16) -> Result<(), Trap> {
            unreachable!()
        }
        fn write32(&mut self, _: u32, _: u32) -> Result<(), Trap> {
            unreachable!()
        }
    }

    fn fp_hart(mode: u8) -> Hart {
        let mut hart = Hart::new(0);
        hart.csrs.write_raw(CSR_MSTATUS, 2 << 13);
        hart.csrs.write_raw(CSR_FCSR, u32::from(mode) << 5);
        hart
    }

    fn run(hart: &mut Hart, inst: Instruction) {
        execute(hart, &mut EmptyMemory, inst, 0).unwrap();
    }

    #[test]
    fn exact_subnormal_results_do_not_raise_underflow() {
        for mode in 0..5 {
            let hart = fp_hart(mode);
            let round = resolve_rm(&hart, 7).unwrap();
            assert_eq!(
                f32_mul(f32::MIN_POSITIVE, 0.5, round),
                (f32::from_bits(0x00400000), 0)
            );
            assert_eq!(
                f32_div(f32::MIN_POSITIVE, 2.0, round),
                (f32::from_bits(0x00400000), 0)
            );
            assert_eq!(
                f64_mul(f64::MIN_POSITIVE, 0.5, round),
                (f64::from_bits(0x0008000000000000), 0)
            );
            assert_eq!(
                f64_div(f64::MIN_POSITIVE, 2.0, round),
                (f64::from_bits(0x0008000000000000), 0)
            );
            assert_eq!(f32_div(f32::from_bits(1), 2.0, round).1, UF | NX);
            assert_eq!(f64_div(f64::from_bits(1), 2.0, round).1, UF | NX);
        }
    }

    #[test]
    fn fp_csr_instructions_trap_when_fs_is_off() {
        for csr in [crate::csr::CSR_FFLAGS, crate::csr::CSR_FRM, CSR_FCSR] {
            let instructions = [
                Instruction::Csrrw { rd: 3, rs1: 1, csr },
                Instruction::Csrrs { rd: 3, rs1: 0, csr },
                Instruction::Csrrc { rd: 3, rs1: 1, csr },
                Instruction::Csrrwi {
                    rd: 3,
                    uimm: 1,
                    csr,
                },
                Instruction::Csrrsi {
                    rd: 3,
                    uimm: 0,
                    csr,
                },
                Instruction::Csrrci {
                    rd: 3,
                    uimm: 1,
                    csr,
                },
            ];
            for instruction in instructions {
                let mut hart = Hart::new(0);
                hart.regs.set(3, 0x1234);
                assert_eq!(
                    execute(&mut hart, &mut EmptyMemory, instruction, 0)
                        .unwrap_err()
                        .cause,
                    Trap::IllegalInstruction.cause_code()
                );
                assert_eq!(hart.regs.get(3), 0x1234);
                assert_eq!(hart.csrs.read_raw(CSR_FCSR), 0);
            }
        }
    }

    #[test]
    fn integer_fp_results_dirty_fs_only_when_flags_change() {
        for state in [1, 2] {
            let mut hart = fp_hart(0);
            hart.csrs.write_raw(CSR_MSTATUS, state << 13);
            hart.fregs.set_f32(1, f32::NAN.to_bits());
            hart.fregs.set_f32(2, 1.0f32.to_bits());
            run(
                &mut hart,
                Instruction::FltS {
                    rd: 3,
                    rs1: 1,
                    rs2: 2,
                },
            );
            assert_eq!(hart.csrs.read_raw(CSR_FCSR), NV);
            assert_eq!(
                hart.csrs.read_raw(CSR_MSTATUS) & MSTATUS_FS_MASK,
                MSTATUS_FS_DIRTY
            );
            hart.csrs.write_raw(CSR_MSTATUS, state << 13);
            run(
                &mut hart,
                Instruction::FltS {
                    rd: 3,
                    rs1: 1,
                    rs2: 2,
                },
            );
            assert_eq!(
                hart.csrs.read_raw(CSR_MSTATUS) & MSTATUS_FS_MASK,
                state << 13
            );
            hart.csrs.write_raw(CSR_FCSR, 0);
            hart.fregs.set_f32(1, 1.5f32.to_bits());
            run(
                &mut hart,
                Instruction::FcvtWS {
                    rd: 3,
                    rs1: 1,
                    rm: 0,
                },
            );
            assert_eq!(hart.csrs.read_raw(CSR_FCSR), NX);
            assert_eq!(
                hart.csrs.read_raw(CSR_MSTATUS) & MSTATUS_FS_MASK,
                MSTATUS_FS_DIRTY
            );
        }
    }

    #[test]
    fn amo_physical_read_and_write_errors_keep_store_category_and_va() {
        struct FailingMemory(bool);
        impl Memory for FailingMemory {
            fn read8(&self, _: u32) -> Result<u8, Trap> {
                unreachable!()
            }
            fn read16(&self, _: u32) -> Result<u16, Trap> {
                unreachable!()
            }
            fn read32(&self, _: u32) -> Result<u32, Trap> {
                if self.0 {
                    Ok(1)
                } else {
                    Err(Trap::LoadAccessFault)
                }
            }
            fn write8(&mut self, _: u32, _: u8) -> Result<(), Trap> {
                unreachable!()
            }
            fn write16(&mut self, _: u32, _: u16) -> Result<(), Trap> {
                unreachable!()
            }
            fn write32(&mut self, _: u32, _: u32) -> Result<(), Trap> {
                Err(Trap::StoreAccessFault)
            }
        }
        for readable in [false, true] {
            let mut hart = Hart::new(0);
            assert_eq!(
                amo_load_store(&mut hart, &mut FailingMemory(readable), 0x1234, |old| old
                    + 1),
                Err(TrapInfo::new(Trap::StoreAccessFault, 0x1234))
            );
        }
        let mut hart = Hart::new(0);
        hart.priv_mode = crate::cpu::PRIV_U;
        assert_eq!(
            amo_load_store(&mut hart, &mut EmptyMemory, 0x1234, |old| old),
            Err(TrapInfo::new(Trap::StoreAccessFault, 0x1234))
        );
    }

    #[test]
    fn single_arithmetic_honors_all_static_and_dynamic_rounding_modes() {
        for dynamic in [false, true] {
            for mode in 0..5 {
                let rm = if dynamic { 7 } else { mode };
                let add =
                    [0x3f800000, 0x3f800000, 0x3f800000, 0x3f800001, 0x3f800001][mode as usize];
                let sub =
                    [0x3f800000, 0x3f7fffff, 0x3f7fffff, 0x3f800000, 0x3f800000][mode as usize];
                let mul =
                    [0x3f800002, 0x3f800002, 0x3f800002, 0x3f800003, 0x3f800002][mode as usize];
                let div =
                    [0x3eaaaaab, 0x3eaaaaaa, 0x3eaaaaaa, 0x3eaaaaab, 0x3eaaaaab][mode as usize];
                let sqrt =
                    [0x3fb504f3, 0x3fb504f3, 0x3fb504f3, 0x3fb504f4, 0x3fb504f3][mode as usize];
                let cases = [
                    (
                        Instruction::FaddS {
                            rd: 4,
                            rs1: 1,
                            rs2: 2,
                            rm,
                        },
                        [0x3f800000, 0x33800000, 0],
                        add,
                    ),
                    (
                        Instruction::FsubS {
                            rd: 4,
                            rs1: 1,
                            rs2: 2,
                            rm,
                        },
                        [0x3f800000, 0x33000000, 0],
                        sub,
                    ),
                    (
                        Instruction::FmulS {
                            rd: 4,
                            rs1: 1,
                            rs2: 2,
                            rm,
                        },
                        [0x3f800001, 0x3f800001, 0],
                        mul,
                    ),
                    (
                        Instruction::FdivS {
                            rd: 4,
                            rs1: 1,
                            rs2: 2,
                            rm,
                        },
                        [0x3f800000, 0x40400000, 0],
                        div,
                    ),
                    (
                        Instruction::FsqrtS { rd: 4, rs1: 1, rm },
                        [0x40000000, 0, 0],
                        sqrt,
                    ),
                    (
                        Instruction::FmaddS {
                            rd: 4,
                            rs1: 1,
                            rs2: 2,
                            rs3: 3,
                            rm,
                        },
                        [0x3f800000, 0x3f800000, 0x33800000],
                        add,
                    ),
                    (
                        Instruction::FmsubS {
                            rd: 4,
                            rs1: 1,
                            rs2: 2,
                            rs3: 3,
                            rm,
                        },
                        [0x3f800000, 0x3f800000, 0xb3800000],
                        add,
                    ),
                    (
                        Instruction::FnmsubS {
                            rd: 4,
                            rs1: 1,
                            rs2: 2,
                            rs3: 3,
                            rm,
                        },
                        [0xbf800000, 0x3f800000, 0x33800000],
                        add,
                    ),
                    (
                        Instruction::FnmaddS {
                            rd: 4,
                            rs1: 1,
                            rs2: 2,
                            rs3: 3,
                            rm,
                        },
                        [0xbf800000, 0x3f800000, 0xb3800000],
                        add,
                    ),
                ];
                for (inst, inputs, expected) in cases {
                    let mut hart = fp_hart(mode);
                    for (i, bits) in inputs.into_iter().enumerate() {
                        hart.fregs.set_f32((i + 1) as u8, bits);
                    }
                    run(&mut hart, inst);
                    assert_eq!(hart.fregs.get_f32(4), expected, "{inst:?}, mode={mode}");
                    assert_eq!(
                        hart.csrs.read_raw(CSR_FCSR),
                        (u32::from(mode) << 5) | NX,
                        "{inst:?}"
                    );
                    assert_eq!(hart.fregs.get(4) >> 32, u32::MAX as u64);
                }
            }
        }
    }

    #[test]
    fn double_arithmetic_honors_all_static_and_dynamic_rounding_modes() {
        for dynamic in [false, true] {
            for mode in 0..5 {
                let rm = if dynamic { 7 } else { mode };
                let add = [
                    0x3ff0000000000000,
                    0x3ff0000000000000,
                    0x3ff0000000000000,
                    0x3ff0000000000001,
                    0x3ff0000000000001,
                ][mode as usize];
                let sub = [
                    0x3ff0000000000000,
                    0x3fefffffffffffff,
                    0x3fefffffffffffff,
                    0x3ff0000000000000,
                    0x3ff0000000000000,
                ][mode as usize];
                let mul = [
                    0x3ff0000000000002,
                    0x3ff0000000000002,
                    0x3ff0000000000002,
                    0x3ff0000000000003,
                    0x3ff0000000000002,
                ][mode as usize];
                let div = [
                    0x3fd5555555555555,
                    0x3fd5555555555555,
                    0x3fd5555555555555,
                    0x3fd5555555555556,
                    0x3fd5555555555555,
                ][mode as usize];
                let sqrt = [
                    0x3ff6a09e667f3bcd,
                    0x3ff6a09e667f3bcc,
                    0x3ff6a09e667f3bcc,
                    0x3ff6a09e667f3bcd,
                    0x3ff6a09e667f3bcd,
                ][mode as usize];
                let cases = [
                    (
                        Instruction::FaddD {
                            rd: 4,
                            rs1: 1,
                            rs2: 2,
                            rm,
                        },
                        [0x3ff0000000000000, 0x3ca0000000000000, 0],
                        add,
                    ),
                    (
                        Instruction::FsubD {
                            rd: 4,
                            rs1: 1,
                            rs2: 2,
                            rm,
                        },
                        [0x3ff0000000000000, 0x3c90000000000000, 0],
                        sub,
                    ),
                    (
                        Instruction::FmulD {
                            rd: 4,
                            rs1: 1,
                            rs2: 2,
                            rm,
                        },
                        [0x3ff0000000000001, 0x3ff0000000000001, 0],
                        mul,
                    ),
                    (
                        Instruction::FdivD {
                            rd: 4,
                            rs1: 1,
                            rs2: 2,
                            rm,
                        },
                        [0x3ff0000000000000, 0x4008000000000000, 0],
                        div,
                    ),
                    (
                        Instruction::FsqrtD { rd: 4, rs1: 1, rm },
                        [0x4000000000000000, 0, 0],
                        sqrt,
                    ),
                    (
                        Instruction::FmaddD {
                            rd: 4,
                            rs1: 1,
                            rs2: 2,
                            rs3: 3,
                            rm,
                        },
                        [0x3ff0000000000000, 0x3ff0000000000000, 0x3ca0000000000000],
                        add,
                    ),
                    (
                        Instruction::FmsubD {
                            rd: 4,
                            rs1: 1,
                            rs2: 2,
                            rs3: 3,
                            rm,
                        },
                        [0x3ff0000000000000, 0x3ff0000000000000, 0xbca0000000000000],
                        add,
                    ),
                    (
                        Instruction::FnmsubD {
                            rd: 4,
                            rs1: 1,
                            rs2: 2,
                            rs3: 3,
                            rm,
                        },
                        [0xbff0000000000000, 0x3ff0000000000000, 0x3ca0000000000000],
                        add,
                    ),
                    (
                        Instruction::FnmaddD {
                            rd: 4,
                            rs1: 1,
                            rs2: 2,
                            rs3: 3,
                            rm,
                        },
                        [0xbff0000000000000, 0x3ff0000000000000, 0xbca0000000000000],
                        add,
                    ),
                ];
                for (inst, inputs, expected) in cases {
                    let mut hart = fp_hart(mode);
                    for (i, bits) in inputs.into_iter().enumerate() {
                        hart.fregs.set((i + 1) as u8, bits);
                    }
                    run(&mut hart, inst);
                    assert_eq!(hart.fregs.get(4), expected, "{inst:?}, mode={mode}");
                    assert_eq!(
                        hart.csrs.read_raw(CSR_FCSR),
                        (u32::from(mode) << 5) | NX,
                        "{inst:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn float_to_integer_honors_signed_unsigned_and_dynamic_rounding() {
        for dynamic in [false, true] {
            for mode in 0..5 {
                let rm = if dynamic { 7 } else { mode };
                for (value, expected) in [
                    (1.5f64, [2i32, 1, 1, 2, 2]),
                    (2.5, [2, 2, 2, 3, 3]),
                    (-1.5, [-2, -1, -2, -1, -2]),
                ] {
                    for single in [false, true] {
                        let mut hart = fp_hart(mode);
                        let inst = if single {
                            hart.fregs.set_f32(1, (value as f32).to_bits());
                            Instruction::FcvtWS { rd: 4, rs1: 1, rm }
                        } else {
                            hart.fregs.set(1, value.to_bits());
                            Instruction::FcvtWD { rd: 4, rs1: 1, rm }
                        };
                        run(&mut hart, inst);
                        assert_eq!(
                            hart.regs.get(4),
                            expected[mode as usize] as u32,
                            "{inst:?}, value={value}"
                        );
                        assert_eq!(hart.csrs.read_raw(CSR_FCSR) & 0x1f, NX);
                    }
                }
                for single in [false, true] {
                    let mut hart = fp_hart(mode);
                    let inst = if single {
                        hart.fregs.set_f32(1, (-0.5f32).to_bits());
                        Instruction::FcvtWuS { rd: 4, rs1: 1, rm }
                    } else {
                        hart.fregs.set(1, (-0.5f64).to_bits());
                        Instruction::FcvtWuD { rd: 4, rs1: 1, rm }
                    };
                    run(&mut hart, inst);
                    assert_eq!(hart.regs.get(4), 0);
                    assert_eq!(
                        hart.csrs.read_raw(CSR_FCSR) & 0x1f,
                        [NX, NX, NV, NX, NV][mode as usize]
                    );
                }
            }
        }
    }

    #[test]
    fn integer_conversion_saturates_after_rounding() {
        for mode in 0..5 {
            for (value, unsigned, result, flags) in [
                (
                    2147483647.5f64,
                    false,
                    i32::MAX as u32,
                    [NV, NX, NX, NV, NV],
                ),
                (
                    -2147483648.5f64,
                    false,
                    i32::MIN as u32,
                    [NX, NX, NV, NX, NV],
                ),
                (4294967295.5f64, true, u32::MAX, [NV, NX, NX, NV, NV]),
            ] {
                let mut hart = fp_hart(mode);
                hart.fregs.set(1, value.to_bits());
                let inst = if unsigned {
                    Instruction::FcvtWuD {
                        rd: 4,
                        rs1: 1,
                        rm: mode,
                    }
                } else {
                    Instruction::FcvtWD {
                        rd: 4,
                        rs1: 1,
                        rm: mode,
                    }
                };
                run(&mut hart, inst);
                assert_eq!(hart.regs.get(4), result);
                assert_eq!(
                    hart.csrs.read_raw(CSR_FCSR) & 0x1f,
                    flags[mode as usize],
                    "value={value}, mode={mode}"
                );
            }
        }
        for single in [false, true] {
            for unsigned in [false, true] {
                for value in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
                    let mut hart = fp_hart(0);
                    let inst = match (single, unsigned) {
                        (true, false) => Instruction::FcvtWS {
                            rd: 4,
                            rs1: 1,
                            rm: 0,
                        },
                        (true, true) => Instruction::FcvtWuS {
                            rd: 4,
                            rs1: 1,
                            rm: 0,
                        },
                        (false, false) => Instruction::FcvtWD {
                            rd: 4,
                            rs1: 1,
                            rm: 0,
                        },
                        (false, true) => Instruction::FcvtWuD {
                            rd: 4,
                            rs1: 1,
                            rm: 0,
                        },
                    };
                    if single {
                        hart.fregs.set_f32(1, (value as f32).to_bits());
                    } else {
                        hart.fregs.set(1, value.to_bits());
                    }
                    run(&mut hart, inst);
                    let expected = if value == f64::NEG_INFINITY {
                        if unsigned {
                            0
                        } else {
                            i32::MIN as u32
                        }
                    } else if unsigned {
                        u32::MAX
                    } else {
                        i32::MAX as u32
                    };
                    assert_eq!(hart.regs.get(4), expected);
                    assert_eq!(hart.csrs.read_raw(CSR_FCSR) & 0x1f, NV);
                }
            }
        }
    }

    #[test]
    fn integer_to_float_and_precision_conversion_honor_rounding() {
        for dynamic in [false, true] {
            for mode in 0..5 {
                let rm = if dynamic { 7 } else { mode };
                for unsigned in [false, true] {
                    let mut hart = fp_hart(mode);
                    hart.regs.set(1, 16777217);
                    let inst = if unsigned {
                        Instruction::FcvtSWu { rd: 4, rs1: 1, rm }
                    } else {
                        Instruction::FcvtSW { rd: 4, rs1: 1, rm }
                    };
                    run(&mut hart, inst);
                    assert_eq!(
                        hart.fregs.get_f32(4),
                        [0x4b800000, 0x4b800000, 0x4b800000, 0x4b800001, 0x4b800001][mode as usize]
                    );
                    assert_eq!(hart.csrs.read_raw(CSR_FCSR) & 0x1f, NX);
                }
                let mut hart = fp_hart(mode);
                hart.fregs.set(1, (1.0 + 2.0f64.powi(-24)).to_bits());
                run(&mut hart, Instruction::FcvtSD { rd: 4, rs1: 1, rm });
                assert_eq!(
                    hart.fregs.get_f32(4),
                    [0x3f800000, 0x3f800000, 0x3f800000, 0x3f800001, 0x3f800001][mode as usize]
                );
                assert_eq!(hart.csrs.read_raw(CSR_FCSR) & 0x1f, NX);
                for unsigned in [false, true] {
                    let mut hart = fp_hart(mode);
                    hart.regs.set(1, u32::MAX);
                    let inst = if unsigned {
                        Instruction::FcvtDWu { rd: 4, rs1: 1, rm }
                    } else {
                        Instruction::FcvtDW { rd: 4, rs1: 1, rm }
                    };
                    run(&mut hart, inst);
                    assert_eq!(
                        hart.fregs.get(4),
                        if unsigned {
                            (u32::MAX as f64).to_bits()
                        } else {
                            (-1.0f64).to_bits()
                        }
                    );
                    assert_eq!(hart.csrs.read_raw(CSR_FCSR) & 0x1f, 0);
                }
                let mut hart = fp_hart(mode);
                hart.fregs.set_f32(1, 1);
                run(&mut hart, Instruction::FcvtDS { rd: 4, rs1: 1, rm });
                assert_eq!(hart.fregs.get(4), 2.0f64.powi(-149).to_bits());
                assert_eq!(hart.csrs.read_raw(CSR_FCSR) & 0x1f, 0);
            }
        }
    }

    #[test]
    fn fused_operations_round_only_once() {
        let mut hart = fp_hart(0);
        hart.fregs.set_f32(1, 0x3f800001);
        hart.fregs.set_f32(2, 0x3f7ffffe);
        hart.fregs.set_f32(3, 0x3f800000);
        run(
            &mut hart,
            Instruction::FmsubS {
                rd: 4,
                rs1: 1,
                rs2: 2,
                rs3: 3,
                rm: 0,
            },
        );
        assert_eq!(hart.fregs.get_f32(4), 0xa8800000);
        assert_eq!(hart.csrs.read_raw(CSR_FCSR) & 0x1f, 0);
        hart.fregs.set(1, 0x3ff0000000000001);
        hart.fregs.set(2, 0x3feffffffffffffe);
        hart.fregs.set(3, 0x3ff0000000000000);
        run(
            &mut hart,
            Instruction::FmsubD {
                rd: 4,
                rs1: 1,
                rs2: 2,
                rs3: 3,
                rm: 0,
            },
        );
        assert_eq!(hart.fregs.get(4), 0xb970000000000000);
        assert_eq!(hart.csrs.read_raw(CSR_FCSR) & 0x1f, 0);
    }

    #[test]
    fn floating_point_flags_and_special_values_are_preserved() {
        for mode in 0..5 {
            let round = resolve_rm(&fp_hart(mode), mode).unwrap();
            let (s, flags) = f32_add(1.0, -1.0, round);
            assert_eq!(s.to_bits(), if mode == 2 { 0x80000000 } else { 0 });
            assert_eq!(flags, 0);
            let (d, flags) = f64_add(1.0, -1.0, round);
            assert_eq!(d.to_bits(), if mode == 2 { 0x8000000000000000 } else { 0 });
            assert_eq!(flags, 0);
            assert_eq!(f32_sqrt(-0.0, round).0.to_bits(), 0x80000000);
            assert_eq!(f64_sqrt(-0.0, round).0.to_bits(), 0x8000000000000000);
            assert_eq!(f32_sqrt(4.0, round), (2.0, 0));
            assert_eq!(f64_sqrt(4.0, round), (2.0, 0));
            assert_eq!(f32_mul(f32::MIN_POSITIVE, 0.5, round).1, 0);
            assert_eq!(f64_mul(f64::MIN_POSITIVE, 0.5, round).1, 0);
            assert_eq!(f32_mul(f32::from_bits(1), 0.5, round).1, UF | NX);
            assert_eq!(f64_mul(f64::from_bits(1), 0.5, round).1, UF | NX);
            assert_eq!(f32_mul(f32::MAX, 2.0, round).1, OF | NX);
            assert_eq!(f64_mul(f64::MAX, 2.0, round).1, OF | NX);
        }
        let round = Round::NearestTiesToEven;
        assert_eq!(f32_div(1.0, 0.0, round), (f32::INFINITY, DZ));
        assert_eq!(f64_div(1.0, 0.0, round), (f64::INFINITY, DZ));
        for (value, flag) in [
            (f32::from_bits(0x7f800001), NV),
            (f32::from_bits(0x7fc12345), 0),
            (-1.0, NV),
        ] {
            let (r, flags) = f32_sqrt(value, round);
            assert_eq!(r.to_bits(), 0x7fc00000);
            assert_eq!(flags, flag);
        }
        for (value, flag) in [
            (f64::from_bits(0x7ff0000000000001), NV),
            (f64::from_bits(0x7ff8123456789abc), 0),
            (-1.0, NV),
        ] {
            let (r, flags) = f64_sqrt(value, round);
            assert_eq!(r.to_bits(), 0x7ff8000000000000);
            assert_eq!(flags, flag);
        }
        let mut hart = fp_hart(3);
        hart.csrs.write_raw(CSR_FCSR, (3 << 5) | DZ);
        hart.fregs.set_f32(1, 1.0f32.to_bits());
        hart.fregs.set_f32(2, 0x33800000);
        run(
            &mut hart,
            Instruction::FaddS {
                rd: 4,
                rs1: 1,
                rs2: 2,
                rm: 7,
            },
        );
        assert_eq!(hart.csrs.read_raw(CSR_FCSR), (3 << 5) | DZ | NX);
    }

    #[test]
    fn directed_overflow_and_near_overflow_report_distinct_flags() {
        for mode in 0..5 {
            let round = resolve_rm(&fp_hart(mode), mode).unwrap();
            for sign in [1.0, -1.0] {
                let (s, flags) = f32_mul(sign as f32 * f32::MAX, 2.0, round);
                assert_eq!(flags, OF | NX);
                let infinite = mode == 0
                    || mode == 4
                    || (sign > 0.0 && mode == 3)
                    || (sign < 0.0 && mode == 2);
                assert_eq!(s.is_infinite(), infinite);
                let (d, flags) = f64_mul(sign * f64::MAX, 2.0, round);
                assert_eq!(flags, OF | NX);
                assert_eq!(d.is_infinite(), infinite);
            }
            let mut hart = fp_hart(mode);
            hart.fregs.set(1, (2.0f64).powi(128).to_bits());
            run(
                &mut hart,
                Instruction::FcvtSD {
                    rd: 4,
                    rs1: 1,
                    rm: mode,
                },
            );
            assert_eq!(hart.csrs.read_raw(CSR_FCSR) & 0x1f, OF | NX);
        }
        let round = Round::TowardZero;
        assert_eq!(f32_add(f32::MAX, f32::from_bits(1), round), (f32::MAX, NX));
        assert_eq!(f64_add(f64::MAX, f64::from_bits(1), round), (f64::MAX, NX));
        assert_eq!(
            f32_fma(2.0f32.powi(127), 2.0, -f32::from_bits(1), round),
            (f32::MAX, NX)
        );
        assert_eq!(
            f64_fma(2.0f64.powi(1023), 2.0, -f64::from_bits(1), round),
            (f64::MAX, NX)
        );
    }

    #[test]
    fn square_root_handles_subnormals_and_ieee_samples() {
        let round = Round::NearestTiesToEven;
        for bits in [1, 2, 3, 0x7fffff, 0x800000, 0x7f7fffff] {
            let value = f32::from_bits(bits);
            assert_eq!(f32_sqrt(value, round).0.to_bits(), value.sqrt().to_bits());
        }
        for bits in [
            1,
            2,
            3,
            0xfffffffffffff,
            0x10000000000000,
            0x7fefffffffffffff,
        ] {
            let value = f64::from_bits(bits);
            assert_eq!(f64_sqrt(value, round).0.to_bits(), value.sqrt().to_bits());
        }
        let mut seed = 0x123456789abcdef0u64;
        for _ in 0..256 {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            let s = f32::from_bits((seed as u32) & 0x7f7fffff);
            let d = f64::from_bits(seed & 0x7fefffffffffffff);
            assert_eq!(f32_sqrt(s, round).0.to_bits(), s.sqrt().to_bits());
            assert_eq!(f64_sqrt(d, round).0.to_bits(), d.sqrt().to_bits());
        }
    }

    #[test]
    fn reserved_rounding_modes_trap_before_modifying_state() {
        for (rm, frm) in [(5, 0), (6, 0), (7, 5), (7, 6), (7, 7)] {
            let cases = [
                Instruction::FaddS {
                    rd: 4,
                    rs1: 1,
                    rs2: 2,
                    rm,
                },
                Instruction::FaddD {
                    rd: 4,
                    rs1: 1,
                    rs2: 2,
                    rm,
                },
                Instruction::FsqrtS { rd: 4, rs1: 1, rm },
                Instruction::FsqrtD { rd: 4, rs1: 1, rm },
                Instruction::FcvtWS { rd: 4, rs1: 1, rm },
                Instruction::FcvtWuD { rd: 4, rs1: 1, rm },
                Instruction::FcvtSW { rd: 4, rs1: 1, rm },
                Instruction::FcvtDW { rd: 4, rs1: 1, rm },
                Instruction::FcvtDWu { rd: 4, rs1: 1, rm },
                Instruction::FcvtSD { rd: 4, rs1: 1, rm },
                Instruction::FcvtDS { rd: 4, rs1: 1, rm },
            ];
            for inst in cases {
                let mut hart = fp_hart(frm);
                hart.fregs.set(4, 0x12345678);
                hart.regs.set(4, 0x87654321);
                let mstatus = hart.csrs.read_raw(CSR_MSTATUS);
                let err = execute(&mut hart, &mut EmptyMemory, inst, 0).unwrap_err();
                assert_eq!(err.cause, Trap::IllegalInstruction.cause_code());
                assert_eq!(hart.fregs.get(4), 0x12345678);
                assert_eq!(hart.regs.get(4), 0x87654321);
                assert_eq!(hart.csrs.read_raw(CSR_FCSR), u32::from(frm) << 5);
                assert_eq!(hart.csrs.read_raw(CSR_MSTATUS), mstatus);
            }
        }
    }
}
