//! KVM `x86_64` boot vCPU registers.

use crate::kvm::KvmError;
use crate::x86::{self, Segment};
use kvm_bindings::{CpuId, kvm_regs, kvm_segment, kvm_sregs};
use kvm_ioctls::VcpuFd;

fn kvm_segment(segment: Segment) -> kvm_segment {
    kvm_segment {
        base: Segment::BASE,
        limit: Segment::LIMIT,
        selector: segment.selector,
        type_: segment.descriptor_type,
        present: 1,
        dpl: 0,
        db: segment.is_32_bit_default.into(),
        s: 1,
        l: segment.is_long_mode.into(),
        g: 1,
        avl: 0,
        unusable: 0,
        padding: 0,
    }
}

fn configure_sregs(vcpu: &VcpuFd) -> Result<(), KvmError> {
    let mut sregs: kvm_sregs = vcpu
        .get_sregs()
        .map_err(|e| KvmError::Operation("KVM_GET_SREGS", e))?;
    let data = kvm_segment(x86::DATA_SEGMENT);
    sregs.cs = kvm_segment(x86::CODE_SEGMENT);
    sregs.ds = data;
    sregs.es = data;
    sregs.fs = data;
    sregs.gs = data;
    sregs.ss = data;
    sregs.gdt.base = x86::GDT_BASE;
    sregs.gdt.limit = x86::GDT_LIMIT;
    sregs.cr0 = x86::CR0_PROTECTED_PAGING;
    sregs.cr3 = x86::CR3_PML4;
    sregs.cr4 = x86::CR4_PAE;
    sregs.efer = x86::EFER_LME_LMA;
    vcpu.set_sregs(&sregs)
        .map_err(|e| KvmError::Operation("KVM_SET_SREGS", e))?;
    Ok(())
}

fn setup_regs(vcpu: &VcpuFd, entry: u64, boot_argument: u64) -> Result<(), KvmError> {
    vcpu.set_regs(&kvm_regs {
        rip: entry,
        rsi: boot_argument,
        rflags: x86::RFLAGS,
        rsp: x86::RSP,
        ..Default::default()
    })
    .map_err(|e| KvmError::Operation("KVM_SET_REGS", e))?;
    Ok(())
}

pub(super) fn setup_bsp_planned(
    cpuid: &CpuId,
    vcpu: &VcpuFd,
    entry: u64,
    boot_argument: u64,
) -> Result<(), KvmError> {
    vcpu.set_cpuid2(cpuid)
        .map_err(|e| KvmError::Operation("KVM_SET_CPUID2", e))?;
    configure_sregs(vcpu)?;
    setup_regs(vcpu, entry, boot_argument)
}
