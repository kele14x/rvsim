//! Sv32 virtual-to-physical address translation.
//!
//! Translation is performed on every memory access (no TLB). M-mode bypasses
//! translation, as does `satp.MODE = Bare`. For loads/stores in M-mode with
//! `mstatus.MPRV = 1`, the effective privilege is `mstatus.MPP`.
//!
//! We do not auto-set the A/D bits — a missing A (or D on a store) raises a
//! page fault, matching what `rv32si-p-dirty` expects and how Linux's page
//! fault handler is written.

use crate::cpu::{Hart, PRIV_M, PRIV_S};
use crate::csr::{
    CSR_MSTATUS, CSR_SATP, MSTATUS_MPP_MASK, MSTATUS_MPP_SHIFT, MSTATUS_MPRV, MSTATUS_MXR,
    MSTATUS_SUM,
};
use crate::mem::Memory;
use crate::pmp;
use crate::trap::{Trap, TrapInfo};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccessType {
    Fetch,
    Load,
    Store,
}

impl AccessType {
    fn page_fault(self) -> Trap {
        match self {
            AccessType::Fetch => Trap::InstructionPageFault,
            AccessType::Load => Trap::LoadPageFault,
            AccessType::Store => Trap::StorePageFault,
        }
    }

    fn access_fault(self) -> Trap {
        match self {
            AccessType::Fetch => Trap::InstructionAccessFault,
            AccessType::Load => Trap::LoadAccessFault,
            AccessType::Store => Trap::StoreAccessFault,
        }
    }
}

// PTE bit positions (Sv32)
const PTE_V: u32 = 1 << 0;
const PTE_R: u32 = 1 << 1;
const PTE_W: u32 = 1 << 2;
const PTE_X: u32 = 1 << 3;
const PTE_U: u32 = 1 << 4;
const PTE_A: u32 = 1 << 6;
const PTE_D: u32 = 1 << 7;

const PAGE_SIZE: u32 = 4096;
const LEVELS: i32 = 2;

/// Translate a virtual address to a physical address, walking the Sv32 page table.
///
/// Returns `Err(page_fault_on_va)` on any failure. The error's `tval` is always
/// the original virtual address (per Privileged spec).
pub fn translate<M: Memory>(
    hart: &Hart,
    mem: &M,
    va: u32,
    access: AccessType,
) -> Result<u32, TrapInfo> {
    translate_sized(hart, mem, va, access, 1)
}

pub fn translate_sized<M: Memory>(
    hart: &Hart,
    mem: &M,
    va: u32,
    access: AccessType,
    len: u32,
) -> Result<u32, TrapInfo> {
    let mstatus = hart.csrs.read_raw(CSR_MSTATUS);

    // Effective privilege: fetches always use current priv; loads/stores in
    // M-mode with MPRV=1 use MPP.
    let eff_priv = if access == AccessType::Fetch {
        hart.priv_mode
    } else if hart.priv_mode == PRIV_M && (mstatus & MSTATUS_MPRV) != 0 {
        ((mstatus & MSTATUS_MPP_MASK) >> MSTATUS_MPP_SHIFT) as u8
    } else {
        hart.priv_mode
    };

    let satp = hart.csrs.read_raw(CSR_SATP);
    let mode = (satp >> 31) & 1;

    // M-mode (effective) or Bare mode: identity translation. PMP still applies.
    if eff_priv == PRIV_M || mode == 0 {
        pmp::check(hart, va, len, va, access, eff_priv)?;
        return Ok(va);
    }

    // Sv32 walk.
    let vpn = [(va >> 12) & 0x3FF, (va >> 22) & 0x3FF]; // vpn[0], vpn[1]
    let root_ppn = satp & 0x003F_FFFF;
    let mut a = u64::from(root_ppn) * u64::from(PAGE_SIZE);
    let mut i: i32 = LEVELS - 1;

    let pte;
    let level;
    loop {
        let pte_addr = u32::try_from(a + u64::from(vpn[i as usize]) * 4)
            .map_err(|_| TrapInfo::new(access.access_fault(), va))?;
        pmp::check(hart, pte_addr, 4, va, AccessType::Load, PRIV_S)
            .map_err(|_| TrapInfo::new(access.access_fault(), va))?;
        let p = mem
            .read32(pte_addr)
            .map_err(|_| TrapInfo::new(access.access_fault(), va))?;

        // Invalid or reserved encoding (W=1, R=0).
        if (p & PTE_V) == 0 || ((p & PTE_R) == 0 && (p & PTE_W) != 0) {
            return Err(TrapInfo::new(access.page_fault(), va));
        }

        // Leaf?
        if (p & (PTE_R | PTE_X)) != 0 {
            pte = p;
            level = i;
            break;
        }

        // Non-leaf: descend.
        i -= 1;
        if i < 0 {
            return Err(TrapInfo::new(access.page_fault(), va));
        }
        // Next-level page table base = PPN field shifted up to byte address.
        // PPN[1] = bits 31:20 of PTE, PPN[0] = bits 19:10.
        let ppn = (p >> 10) & 0x003F_FFFF;
        a = u64::from(ppn) * u64::from(PAGE_SIZE);
    }

    // Permission checks on the leaf PTE.
    match access {
        AccessType::Fetch => {
            if (pte & PTE_X) == 0 {
                return Err(TrapInfo::new(access.page_fault(), va));
            }
        }
        AccessType::Load => {
            // Loads need R; MXR allows X to substitute.
            let mxr = (mstatus & MSTATUS_MXR) != 0;
            let readable = (pte & PTE_R) != 0 || (mxr && (pte & PTE_X) != 0);
            if !readable {
                return Err(TrapInfo::new(access.page_fault(), va));
            }
        }
        AccessType::Store => {
            if (pte & PTE_W) == 0 {
                return Err(TrapInfo::new(access.page_fault(), va));
            }
        }
    }

    // U/S permission interaction.
    let is_user_page = (pte & PTE_U) != 0;
    if eff_priv == 0 {
        // U-mode: page must be U.
        if !is_user_page {
            return Err(TrapInfo::new(access.page_fault(), va));
        }
    } else {
        // S-mode (eff_priv == 1) accessing a U page:
        //   - Fetches always fault.
        //   - Loads/stores fault unless SUM is set.
        if is_user_page {
            if access == AccessType::Fetch {
                return Err(TrapInfo::new(access.page_fault(), va));
            }
            if (mstatus & MSTATUS_SUM) == 0 {
                return Err(TrapInfo::new(access.page_fault(), va));
            }
        }
    }

    // Megapage misalignment: leaf at level 1 with non-zero PPN[0].
    let ppn1 = (pte >> 20) & 0xFFF; // PTE bits 31:20
    let ppn0 = (pte >> 10) & 0x3FF; // PTE bits 19:10
    if level > 0 && ppn0 != 0 {
        return Err(TrapInfo::new(access.page_fault(), va));
    }

    // A/D bit check (fault rather than auto-set).
    if (pte & PTE_A) == 0 {
        return Err(TrapInfo::new(access.page_fault(), va));
    }
    if access == AccessType::Store && (pte & PTE_D) == 0 {
        return Err(TrapInfo::new(access.page_fault(), va));
    }

    // Assemble the physical address.
    let offset = va & 0xFFF;
    let pa = if level == 1 {
        // Megapage: PA[33:22] = ppn1, PA[21:12] = vpn[0]
        (u64::from(ppn1) << 22) | u64::from((vpn[0] << 12) | offset)
    } else {
        // 4 KiB page: PA[33:22] = ppn1, PA[21:12] = ppn0
        (u64::from(ppn1) << 22) | u64::from((ppn0 << 12) | offset)
    };
    let pa = u32::try_from(pa).map_err(|_| TrapInfo::new(access.access_fault(), va))?;
    pmp::check(hart, pa, len, va, access, eff_priv)?;
    Ok(pa)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cpu::{Hart, PRIV_S, PRIV_U};
    use crate::csr::{CSR_MSTATUS, CSR_SATP};
    use crate::mem::Memory;
    use crate::trap::Trap;

    // Tiny in-memory backing store for tests.
    struct VecMem(Vec<u8>);
    impl VecMem {
        fn new(size: usize) -> Self {
            Self(vec![0u8; size])
        }
    }
    impl Memory for VecMem {
        fn read8(&self, addr: u32) -> Result<u8, Trap> {
            self.0
                .get(addr as usize)
                .copied()
                .ok_or(Trap::LoadAccessFault)
        }
        fn read16(&self, addr: u32) -> Result<u16, Trap> {
            let a = addr as usize;
            if a + 2 > self.0.len() {
                return Err(Trap::LoadAccessFault);
            }
            Ok(u16::from_le_bytes([self.0[a], self.0[a + 1]]))
        }
        fn read32(&self, addr: u32) -> Result<u32, Trap> {
            let a = addr as usize;
            if a + 4 > self.0.len() {
                return Err(Trap::LoadAccessFault);
            }
            Ok(u32::from_le_bytes([
                self.0[a],
                self.0[a + 1],
                self.0[a + 2],
                self.0[a + 3],
            ]))
        }
        fn write8(&mut self, addr: u32, val: u8) -> Result<(), Trap> {
            *self
                .0
                .get_mut(addr as usize)
                .ok_or(Trap::StoreAccessFault)? = val;
            Ok(())
        }
        fn write16(&mut self, addr: u32, val: u16) -> Result<(), Trap> {
            let a = addr as usize;
            if a + 2 > self.0.len() {
                return Err(Trap::StoreAccessFault);
            }
            let b = val.to_le_bytes();
            self.0[a] = b[0];
            self.0[a + 1] = b[1];
            Ok(())
        }
        fn write32(&mut self, addr: u32, val: u32) -> Result<(), Trap> {
            let a = addr as usize;
            if a + 4 > self.0.len() {
                return Err(Trap::StoreAccessFault);
            }
            let b = val.to_le_bytes();
            self.0[a] = b[0];
            self.0[a + 1] = b[1];
            self.0[a + 2] = b[2];
            self.0[a + 3] = b[3];
            Ok(())
        }
    }

    fn pte(ppn: u32, flags: u32) -> u32 {
        (ppn << 10) | flags
    }

    /// Install a NAPOT PMP entry covering the whole address space with R+W+X.
    /// Lets MMU tests run in S/U-mode without PMP getting in the way.
    fn permissive_pmp(hart: &mut Hart) {
        use crate::csr::{CSR_PMPADDR0, CSR_PMPCFG0};
        hart.csrs.write_raw(CSR_PMPADDR0, 0x7FFF_FFFF);
        hart.csrs.write_raw(CSR_PMPCFG0, 0x1F); // NAPOT | R | W | X
    }

    /// Build a simple identity mapping for one 4 KiB page using two-level walk.
    /// Root table at PA 0x1000, second-level at PA 0x2000, target page at PA 0x3000.
    fn setup_one_page(perms: u32) -> (Hart, VecMem) {
        let mut mem = VecMem::new(0x10000);
        let leaf = pte(0x3, PTE_V | PTE_A | PTE_D | perms | PTE_U); // PPN = 3 → PA 0x3000
        let inner = pte(0x2, PTE_V); // points at second-level at PA 0x2000
                                     // Root PTE at index 0 of root table (covers VA 0..4 MiB)
        mem.write32(0x1000, inner).unwrap();
        // Second-level PTE at index 3 (covers VA 0x3000..0x4000)
        mem.write32(0x2000 + 3 * 4, leaf).unwrap();

        let mut hart = Hart::new(0);
        hart.priv_mode = PRIV_U;
        // satp: MODE=1, PPN=0x1 (root at PA 0x1000)
        hart.csrs.write_raw(CSR_SATP, (1 << 31) | 0x1);
        permissive_pmp(&mut hart);
        (hart, mem)
    }

    #[test]
    fn sv32_high_physical_addresses_never_alias_low_memory() {
        for access in [AccessType::Fetch, AccessType::Load, AccessType::Store] {
            for high in [0x100000, 0x200000, 0x300000] {
                for location in 0..4 {
                    let (mut hart, mut mem) = setup_one_page(PTE_R | PTE_W | PTE_X);
                    let flags = PTE_V | PTE_R | PTE_W | PTE_X | PTE_U | PTE_A | PTE_D;
                    match location {
                        0 => hart.csrs.write_raw(CSR_SATP, 0x80000001 | high),
                        1 => mem.write32(0x1000, pte(high | 2, PTE_V)).unwrap(),
                        2 => mem.write32(0x200c, pte(high | 3, flags)).unwrap(),
                        3 => mem.write32(0x1000, pte(high, flags)).unwrap(),
                        _ => unreachable!(),
                    }
                    assert_eq!(
                        translate(&hart, &mem, 0x3abc, access),
                        Err(TrapInfo::new(access.access_fault(), 0x3abc))
                    );
                }
            }
        }
    }

    #[test]
    fn amo_page_faults_use_store_category_without_side_effects() {
        use crate::decode::Instruction;
        use crate::execute::execute;
        let instructions = [
            Instruction::AmoswapW {
                rd: 3,
                rs1: 1,
                rs2: 2,
            },
            Instruction::AmoaddW {
                rd: 3,
                rs1: 1,
                rs2: 2,
            },
            Instruction::AmoxorW {
                rd: 3,
                rs1: 1,
                rs2: 2,
            },
            Instruction::AmoandW {
                rd: 3,
                rs1: 1,
                rs2: 2,
            },
            Instruction::AmoorW {
                rd: 3,
                rs1: 1,
                rs2: 2,
            },
            Instruction::AmominW {
                rd: 3,
                rs1: 1,
                rs2: 2,
            },
            Instruction::AmomaxW {
                rd: 3,
                rs1: 1,
                rs2: 2,
            },
            Instruction::AmominuW {
                rd: 3,
                rs1: 1,
                rs2: 2,
            },
            Instruction::AmomaxuW {
                rd: 3,
                rs1: 1,
                rs2: 2,
            },
        ];
        for instruction in instructions {
            for permissions in [PTE_X, PTE_R, PTE_R | PTE_W] {
                let (mut hart, mut mem) = setup_one_page(permissions);
                if permissions == PTE_R | PTE_W {
                    mem.write32(0x200c, 0).unwrap();
                }
                hart.regs.set(1, 0x3000);
                hart.regs.set(3, 0x55);
                mem.write32(0x3000, 0x1234).unwrap();
                let error = execute(&mut hart, &mut mem, instruction, 0).unwrap_err();
                assert_eq!(error, TrapInfo::new(Trap::StorePageFault, 0x3000));
                assert_eq!(hart.regs.get(3), 0x55);
                assert_eq!(mem.read32(0x3000).unwrap(), 0x1234);
            }
        }
    }

    #[test]
    fn translate_u_mode_4k_page() {
        let (hart, mem) = setup_one_page(PTE_R | PTE_W | PTE_X);
        // VA 0x3000 → PA 0x3000 (identity).
        assert_eq!(
            translate(&hart, &mem, 0x3000, AccessType::Load).unwrap(),
            0x3000
        );
        assert_eq!(
            translate(&hart, &mem, 0x3abc, AccessType::Store).unwrap(),
            0x3abc
        );
        assert_eq!(
            translate(&hart, &mem, 0x3fff, AccessType::Fetch).unwrap(),
            0x3fff
        );
    }

    #[test]
    fn translate_invalid_pte() {
        let (mut hart, mut mem) = setup_one_page(PTE_R);
        // Clear V on the leaf.
        let leaf = pte(0x3, PTE_A | PTE_D | PTE_R | PTE_U);
        mem.write32(0x2000 + 3 * 4, leaf).unwrap();
        hart.priv_mode = PRIV_U;
        let err = translate(&hart, &mem, 0x3000, AccessType::Load).unwrap_err();
        assert_eq!(err.cause, Trap::LoadPageFault.cause_code());
        assert_eq!(err.tval, 0x3000);
    }

    #[test]
    fn translate_reserved_encoding_w_without_r() {
        let (hart, mut mem) = setup_one_page(PTE_W);
        // Override leaf: W set, R clear, V set → reserved.
        let leaf = pte(0x3, PTE_V | PTE_A | PTE_D | PTE_W | PTE_U);
        mem.write32(0x2000 + 3 * 4, leaf).unwrap();
        let err = translate(&hart, &mem, 0x3000, AccessType::Load).unwrap_err();
        assert_eq!(err.cause, Trap::LoadPageFault.cause_code());
    }

    #[test]
    fn translate_store_without_d_faults() {
        let (hart, mut mem) = setup_one_page(PTE_R | PTE_W);
        // Drop D bit.
        let leaf = pte(0x3, PTE_V | PTE_A | PTE_R | PTE_W | PTE_U);
        mem.write32(0x2000 + 3 * 4, leaf).unwrap();
        // Load still succeeds (A is set).
        assert!(translate(&hart, &mem, 0x3000, AccessType::Load).is_ok());
        // Store faults because D=0.
        let err = translate(&hart, &mem, 0x3000, AccessType::Store).unwrap_err();
        assert_eq!(err.cause, Trap::StorePageFault.cause_code());
    }

    #[test]
    fn translate_no_a_faults() {
        let (hart, mut mem) = setup_one_page(PTE_R);
        // Drop A bit.
        let leaf = pte(0x3, PTE_V | PTE_R | PTE_U);
        mem.write32(0x2000 + 3 * 4, leaf).unwrap();
        let err = translate(&hart, &mem, 0x3000, AccessType::Load).unwrap_err();
        assert_eq!(err.cause, Trap::LoadPageFault.cause_code());
    }

    #[test]
    fn translate_smode_user_page_without_sum() {
        let (mut hart, mem) = setup_one_page(PTE_R);
        hart.priv_mode = PRIV_S;
        // SUM = 0, accessing U page → fault.
        let err = translate(&hart, &mem, 0x3000, AccessType::Load).unwrap_err();
        assert_eq!(err.cause, Trap::LoadPageFault.cause_code());

        // With SUM set, loads/stores work; fetches still fault.
        hart.csrs.write_raw(CSR_MSTATUS, MSTATUS_SUM);
        assert!(translate(&hart, &mem, 0x3000, AccessType::Load).is_ok());
        let err = translate(&hart, &mem, 0x3000, AccessType::Fetch).unwrap_err();
        assert_eq!(err.cause, Trap::InstructionPageFault.cause_code());
    }

    #[test]
    fn translate_mmode_bypasses() {
        let (mut hart, mem) = setup_one_page(0);
        hart.priv_mode = PRIV_M;
        // satp set but M-mode → identity, regardless of perms.
        assert_eq!(
            translate(&hart, &mem, 0x1234, AccessType::Load).unwrap(),
            0x1234
        );
    }

    #[test]
    fn translate_bare_mode() {
        let mut hart = Hart::new(0);
        let mem = VecMem::new(0x100);
        hart.priv_mode = PRIV_U;
        // satp.MODE = 0 (Bare) → identity even in U-mode.
        hart.csrs.write_raw(CSR_SATP, 0);
        permissive_pmp(&mut hart);
        assert_eq!(
            translate(&hart, &mem, 0xdead_beef, AccessType::Load).unwrap(),
            0xdead_beef
        );
    }

    #[test]
    fn translate_megapage() {
        // Root PTE is a leaf with R|W set → 4 MiB megapage.
        // ppn1=0x40 → PA[33:22]=0x40 → PA base 0x1000_0000 (fits in u32).
        let mut mem = VecMem::new(0x10000);
        let leaf = pte(0x40 << 10, PTE_V | PTE_A | PTE_D | PTE_R | PTE_W | PTE_U);
        mem.write32(0x1000, leaf).unwrap();

        let mut hart = Hart::new(0);
        hart.priv_mode = PRIV_U;
        hart.csrs.write_raw(CSR_SATP, (1 << 31) | 0x1);
        permissive_pmp(&mut hart);
        // VA 0x0000_1234 → PA 0x1000_1234 (low 22 bits passed through from VA).
        assert_eq!(
            translate(&hart, &mem, 0x1234, AccessType::Load).unwrap(),
            0x1000_1234
        );
    }

    fn setup_two_pages() -> (Hart, VecMem) {
        let (hart, mut mem) = setup_one_page(PTE_R | PTE_W | PTE_X);
        let flags = PTE_V | PTE_A | PTE_D | PTE_U | PTE_R | PTE_W | PTE_X;
        mem.write32(0x200c, pte(5, flags)).unwrap();
        mem.write32(0x2010, pte(8, flags)).unwrap();
        (hart, mem)
    }

    #[test]
    fn cross_page_loads_use_each_virtual_mapping() {
        for width in [2, 4, 8] {
            for first_len in 1..width {
                let (hart, mut mem) = setup_two_pages();
                let va = 0x4000 - first_len;
                let bytes = [0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88];
                for offset in 0..width {
                    let pa = if offset < first_len {
                        0x6000 - first_len + offset
                    } else {
                        0x8000 + offset - first_len
                    };
                    mem.write8(pa, bytes[offset as usize]).unwrap();
                }
                let result = match width {
                    2 => u64::from(hart.load16(&mem, va).unwrap()),
                    4 => u64::from(hart.load32(&mem, va).unwrap()),
                    8 => hart.load64(&mem, va).unwrap(),
                    _ => unreachable!(),
                };
                let mask = u64::MAX >> ((8 - width) * 8);
                assert_eq!(result, u64::from_le_bytes(bytes) & mask);
            }
        }
    }

    #[test]
    fn cross_page_stores_use_each_virtual_mapping() {
        for width in [2, 4, 8] {
            for first_len in 1..width {
                let (mut hart, mut mem) = setup_two_pages();
                let va = 0x4000 - first_len;
                let val = 0x8877665544332211u64;
                mem.write32(0x6000, 0xdeadbeef).unwrap();
                match width {
                    2 => hart.store16(&mut mem, va, val as u16).unwrap(),
                    4 => hart.store32(&mut mem, va, val as u32).unwrap(),
                    8 => hart.store64(&mut mem, va, val).unwrap(),
                    _ => unreachable!(),
                }
                for offset in 0..width {
                    let pa = if offset < first_len {
                        0x6000 - first_len + offset
                    } else {
                        0x8000 + offset - first_len
                    };
                    assert_eq!(mem.read8(pa).unwrap(), (val >> (offset * 8)) as u8);
                }
                assert_eq!(mem.read32(0x6000).unwrap(), 0xdeadbeef);
            }
        }
    }

    #[test]
    fn cross_page_access_faults_on_unmapped_second_page() {
        let (mut hart, mut mem) = setup_two_pages();
        mem.write32(0x2010, 0).unwrap();
        for width in [2, 4, 8] {
            let load = match width {
                2 => hart.load16(&mem, 0x3fff).map(u64::from),
                4 => hart.load32(&mem, 0x3fff).map(u64::from),
                8 => hart.load64(&mem, 0x3fff),
                _ => unreachable!(),
            }
            .unwrap_err();
            assert_eq!(
                (load.cause, load.tval),
                (Trap::LoadPageFault.cause_code(), 0x4000)
            );
            let store = match width {
                2 => hart.store16(&mut mem, 0x3fff, 0xffff),
                4 => hart.store32(&mut mem, 0x3fff, u32::MAX),
                8 => hart.store64(&mut mem, 0x3fff, u64::MAX),
                _ => unreachable!(),
            }
            .unwrap_err();
            assert_eq!(
                (store.cause, store.tval),
                (Trap::StorePageFault.cause_code(), 0x4000)
            );
            assert_eq!(mem.read8(0x5fff).unwrap(), 0);
        }
    }

    #[test]
    fn cross_page_store_checks_second_page_write_permission() {
        let (mut hart, mut mem) = setup_two_pages();
        mem.write32(0x2010, pte(8, PTE_V | PTE_A | PTE_U | PTE_R))
            .unwrap();
        assert!(hart.load32(&mem, 0x3fff).is_ok());
        let err = hart.store32(&mut mem, 0x3fff, u32::MAX).unwrap_err();
        assert_eq!(
            (err.cause, err.tval),
            (Trap::StorePageFault.cause_code(), 0x4000)
        );
        assert_eq!(mem.read8(0x5fff).unwrap(), 0);
    }

    #[test]
    fn page_walk_pmp_denial_preserves_original_access_and_va() {
        use crate::csr::{CSR_PMPADDR0, CSR_PMPCFG0};
        for denied_table in [0x1000, 0x200c] {
            let (mut hart, mem) = setup_two_pages();
            hart.csrs.write_raw(CSR_PMPADDR0, denied_table >> 2);
            hart.csrs.write_raw(CSR_PMPADDR0 + 1, 0x7fffffff);
            hart.csrs.write_raw(CSR_PMPCFG0, 0x1f10);
            for (access, cause) in [
                (AccessType::Fetch, Trap::InstructionAccessFault),
                (AccessType::Load, Trap::LoadAccessFault),
                (AccessType::Store, Trap::StoreAccessFault),
            ] {
                let err = translate(&hart, &mem, 0x3abc, access).unwrap_err();
                assert_eq!((err.cause, err.tval), (cause.cause_code(), 0x3abc));
            }
        }
    }

    #[test]
    fn page_walk_requires_read_permission_even_for_fetch_and_store() {
        use crate::csr::{CSR_PMPADDR0, CSR_PMPCFG0};
        let (mut hart, mem) = setup_two_pages();
        hart.csrs.write_raw(CSR_PMPADDR0, 0x7fffffff);
        hart.csrs.write_raw(CSR_PMPCFG0, 0x1e);
        for access in [AccessType::Fetch, AccessType::Store] {
            assert!(translate(&hart, &mem, 0x3000, access).is_err());
        }
    }

    #[test]
    fn page_walk_reads_do_not_require_write_or_execute_permission() {
        use crate::csr::{CSR_PMPADDR0, CSR_PMPCFG0};
        let (mut hart, mem) = setup_two_pages();
        hart.csrs.write_raw(CSR_PMPADDR0, 0x1000);
        hart.csrs.write_raw(CSR_PMPADDR0 + 1, 0x7fffffff);
        hart.csrs.write_raw(CSR_PMPCFG0, 0x1f09);
        for access in [AccessType::Fetch, AccessType::Store] {
            assert!(translate(&hart, &mem, 0x3000, access).is_ok());
        }
    }

    #[test]
    fn mprv_page_walk_uses_supervisor_pmp_checks() {
        use crate::csr::{CSR_PMPADDR0, CSR_PMPCFG0};
        let (mut hart, mem) = setup_two_pages();
        hart.priv_mode = PRIV_M;
        hart.csrs.write_raw(CSR_MSTATUS, MSTATUS_MPRV);
        hart.csrs.write_raw(CSR_PMPADDR0, 0x15ff);
        hart.csrs.write_raw(CSR_PMPCFG0, 0x1f);
        let err = hart.load32(&mem, 0x3000).unwrap_err();
        assert_eq!(
            (err.cause, err.tval),
            (Trap::LoadAccessFault.cause_code(), 0x3000)
        );
    }

    #[test]
    fn hart_load_store_and_fetch_check_complete_pmp_width() {
        use crate::csr::{CSR_PMPADDR0, CSR_PMPCFG0};
        let mut hart = Hart::new(0x3002);
        hart.priv_mode = PRIV_U;
        hart.csrs.write_raw(CSR_PMPADDR0, 0x3000 >> 2);
        hart.csrs.write_raw(CSR_PMPCFG0, 0x17);
        let mut mem = VecMem::new(0x10000);
        mem.write32(0x3000, 0x00130001).unwrap();
        assert!(hart.load32(&mem, 0x3000).is_ok());
        assert!(hart.load32(&mem, 0x3001).is_err());
        assert!(hart.load64(&mem, 0x3000).is_err());
        assert!(hart.store32(&mut mem, 0x3001, 0).is_err());
        assert!(hart.store64(&mut mem, 0x3000, 0).is_err());
        let err = hart.fetch_inst(&mem).unwrap_err();
        assert_eq!(err.cause, Trap::InstructionAccessFault.cause_code());
    }

    #[test]
    fn atomic_accesses_obey_pmp_without_store_side_effects() {
        use crate::csr::{CSR_PMPADDR0, CSR_PMPCFG0};
        use crate::decode::Instruction;
        use crate::execute::execute;
        let mut hart = Hart::new(0);
        hart.priv_mode = PRIV_U;
        hart.csrs.write_raw(CSR_PMPADDR0, 0x3000 >> 2);
        hart.csrs.write_raw(CSR_PMPCFG0, 0x10);
        hart.regs.set(1, 0x3000);
        hart.regs.set(2, 0xabcdef01);
        let mut mem = VecMem::new(0x10000);
        mem.write32(0x3000, 0x12345678).unwrap();
        let err = execute(&mut hart, &mut mem, Instruction::LrW { rd: 3, rs1: 1 }, 0).unwrap_err();
        assert_eq!(err.cause, Trap::LoadAccessFault.cause_code());
        hart.csrs.write_raw(CSR_PMPCFG0, 0x11);
        execute(&mut hart, &mut mem, Instruction::LrW { rd: 3, rs1: 1 }, 0).unwrap();
        assert_eq!(hart.regs.get(3), 0x12345678);
        let err = execute(
            &mut hart,
            &mut mem,
            Instruction::ScW {
                rd: 3,
                rs1: 1,
                rs2: 2,
            },
            0,
        )
        .unwrap_err();
        assert_eq!(err.cause, Trap::StoreAccessFault.cause_code());
        assert_eq!(hart.reservation, None);
        let err = execute(
            &mut hart,
            &mut mem,
            Instruction::AmoaddW {
                rd: 3,
                rs1: 1,
                rs2: 2,
            },
            0,
        )
        .unwrap_err();
        assert_eq!(err.cause, Trap::StoreAccessFault.cause_code());
        assert_eq!(mem.read32(0x3000).unwrap(), 0x12345678);
        hart.csrs.write_raw(CSR_PMPCFG0, 0x13);
        execute(
            &mut hart,
            &mut mem,
            Instruction::AmoaddW {
                rd: 3,
                rs1: 1,
                rs2: 2,
            },
            0,
        )
        .unwrap();
        assert_eq!(hart.regs.get(3), 0x12345678);
        assert_eq!(mem.read32(0x3000).unwrap(), 0xbe024579);
    }

    #[test]
    fn contiguous_cross_page_access_cannot_combine_pmp_entries() {
        use crate::csr::{CSR_PMPADDR0, CSR_PMPCFG0};
        let mut hart = Hart::new(0);
        hart.priv_mode = PRIV_U;
        hart.csrs.write_raw(CSR_PMPCFG0, 0x1f1f);
        hart.csrs.write_raw(CSR_PMPADDR0, 0xdff);
        hart.csrs.write_raw(CSR_PMPADDR0 + 1, 0x11ff);
        let mut mem = VecMem::new(0x10000);
        assert!(hart.load32(&mem, 0x3fff).is_err());
        assert!(hart.store32(&mut mem, 0x3fff, u32::MAX).is_err());
        assert_eq!(mem.read32(0x3fff).unwrap(), 0);
    }

    #[test]
    fn cross_page_fetch_uses_second_mapping() {
        let (mut hart, mut mem) = setup_two_pages();
        hart.pc = 0x3ffe;
        mem.write16(0x5ffe, 0x0093).unwrap();
        mem.write16(0x8000, 0x0010).unwrap();
        assert_eq!(hart.fetch_inst(&mem).unwrap(), (0x00100093, 4));
        mem.write32(0x2010, 0).unwrap();
        let err = hart.fetch_inst(&mem).unwrap_err();
        assert_eq!(
            (err.cause, err.tval),
            (Trap::InstructionPageFault.cause_code(), 0x4000)
        );
    }

    #[test]
    fn cross_page_load_wraps_virtual_address_not_physical_address() {
        let (hart, mut mem) = setup_two_pages();
        let flags = PTE_V | PTE_R | PTE_W | PTE_U | PTE_A | PTE_D;
        mem.write32(0x1ffc, pte(9, PTE_V)).unwrap();
        mem.write32(0x9ffc, pte(5, flags)).unwrap();
        mem.write32(0x2000, pte(8, flags)).unwrap();
        mem.write8(0x5fff, 0x11).unwrap();
        mem.write32(0x8000, 0x00443322).unwrap();
        assert_eq!(hart.load32(&mem, u32::MAX).unwrap(), 0x44332211);
    }

    #[test]
    fn translate_misaligned_megapage_faults() {
        let mut mem = VecMem::new(0x10000);
        // ppn1=0x40, ppn0=1 (non-zero!) → misaligned megapage.
        let leaf = pte(
            (0x40 << 10) | 1,
            PTE_V | PTE_A | PTE_D | PTE_R | PTE_W | PTE_U,
        );
        mem.write32(0x1000, leaf).unwrap();
        let mut hart = Hart::new(0);
        hart.priv_mode = PRIV_U;
        hart.csrs.write_raw(CSR_SATP, (1 << 31) | 0x1);
        permissive_pmp(&mut hart);
        let err = translate(&hart, &mem, 0x1234, AccessType::Load).unwrap_err();
        assert_eq!(err.cause, Trap::LoadPageFault.cause_code());
    }
}
