use super::{X86_MAX_VCPUS, configure_topology, hide_virtualization_extensions};
use kvm_bindings::kvm_cpuid_entry2;

fn host_entry() -> kvm_cpuid_entry2 {
    let [function, index, flags, eax, ebx, ecx, edx] = kani::any();
    kvm_cpuid_entry2 {
        function,
        index,
        flags,
        eax,
        ebx,
        ecx,
        edx,
        padding: kani::any(),
    }
}

#[kani::proof]
#[kani::unwind(13)]
fn cpuid_hides_only_vmx_and_svm() {
    let mut entries = [host_entry(), host_entry(), host_entry()];
    let i = kani::any_where(|i: &usize| *i < entries.len());
    let host = entries[i];
    hide_virtualization_extensions(&mut entries);
    let hidden = match host.function {
        1 => 1 << 5,
        0x8000_0001 => 1 << 2,
        _ => 0,
    };
    let ecx = host.ecx & !hidden;
    assert!(entries[i] == kvm_cpuid_entry2 { ecx, ..host });
    kani::cover!(host.function == 1 && ecx != host.ecx);
    kani::cover!(host.function == 0x8000_0001 && ecx != host.ecx);
}

/// Each leaf reports one thread per guest core, independently of the host topology.
#[kani::proof]
#[kani::unwind(13)]
fn cpuid_reports_the_guest_topology() {
    let count = kani::any_where(|n: &u8| (1..=X86_MAX_VCPUS).contains(n));
    let id = kani::any_where(|id: &u8| *id < count);
    let mut entries: [_; 11] = std::array::from_fn(|_| host_entry());
    let i = kani::any_where(|i: &usize| *i < entries.len());
    let host = entries[i];
    configure_topology(&mut entries, count, id);

    let guest = entries[i];
    let last_core = u32::from(count - 1);
    let apic_id = u32::from(id);
    let kvm_cpuid_entry2 {
        eax, ebx, ecx, edx, ..
    } = guest;
    assert!(guest.function == host.function && guest.index == host.index);
    assert!(guest.flags == host.flags && guest.padding == host.padding);
    match host.function {
        1 => {
            assert!(ebx >> 24 == apic_id && (ebx >> 16) & 0xff == u32::from(count));
            assert!(ebx & 0xffff == host.ebx & 0xffff && eax == host.eax);
            assert!(ecx == host.ecx | (1 << 31));
            assert!((edx & (1 << 28) != 0) == (count > 1));
            assert!(edx & !(1 << 28) == host.edx & !(1 << 28));
        }
        4 | 0x8000_001d if host.eax & 31 != 0 => {
            let level = (host.eax >> 5) & 7;
            assert!(eax & 0x3fff == host.eax & 0x3fff);
            assert!((eax >> 14) & 0xfff == if level >= 3 { last_core } else { 0 });
            assert!(eax >> 26 == if host.function == 4 { last_core } else { 0 });
            assert!((ebx, ecx, edx) == (host.ebx, host.ecx, host.edx));
        }
        0xb | 0x1f => assert!((eax, ebx, ecx, edx) == (0, 0, host.index, apic_id)),
        0x8000_0008 => {
            assert!(ecx & 0xff == last_core);
            assert!((ecx >> 12) & 15 == u32::BITS - last_core.leading_zeros());
            assert!(ecx & !0xf0ff == host.ecx & !0xf0ff);
            assert!((eax, ebx, edx) == (host.eax, host.ebx, host.edx));
        }
        0x8000_001e => assert!((eax, ebx, ecx, edx) == (apic_id, apic_id, 0, 0)),
        _ => assert!(guest == host),
    }
    kani::cover!(count == X86_MAX_VCPUS && id == count - 1 && host.function == 1);
    kani::cover!(count == 3 && host.function == 0x8000_0008);
}
