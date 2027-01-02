use super::psci::PsciAction::{PowerOffCaller, Return, StartCpu, StopMachine};
use super::psci::{PsciCall, decide};
use super::{
    ArmDebugOsAccess, ArmMmioAccess, ArmMmioError, MmioRead, MmioWrite, VcpuAction, VcpuExit,
};
use terra_limits::ARM_MAX_VCPUS;

/// Only the four debug OS registers trap as ignored writes or zero reads.
#[kani::proof]
#[kani::unwind(2)]
fn only_debug_os_traps_complete_as_zero_reads_or_ignored_writes() {
    let syndrome: u64 = kani::any();
    let access = ArmDebugOsAccess::decode(syndrome);
    let opcode = syndrome & 0xfc3f_fc1e;
    let recognized = matches!(
        opcode,
        0x6028_0400 | 0x6028_0402 | 0x6028_0406 | 0x6028_0408
    );
    assert!(access.is_some() == recognized);
    if let Some(access) = access {
        let write = access.complete();
        let register = ((syndrome >> 5) & 31) as u8;
        let is_read = syndrome & 1 != 0;
        assert!(write.value == 0);
        assert!(write.register == (is_read && register != 31).then_some(register));
        kani::cover!(syndrome == 0x6228_07e6, "Linux clears OSDLR_EL1 on macOS");
        kani::cover!(write.register.is_some());
        kani::cover!(is_read && register == 31);
    }
    kani::cover!(!recognized);
}

/// Each PSCI call gets its specified action or status. Only a powered-off CPU in this VM
/// can start, and only at the address passed to the entry validator.
#[kani::proof]
#[kani::unwind(10)]
fn psci_only_starts_an_offline_cpu_at_a_valid_entry() {
    let registers: [u64; 4] = kani::any();
    let [function, target, entry, context] = registers;
    let powered: [bool; ARM_MAX_VCPUS as usize] = kani::any();
    let count = kani::any_where(|n: &usize| (1..=powered.len()).contains(n));
    let is_valid: bool = kani::any();
    let mut checked = None;
    let action = decide(
        PsciCall::from_registers(registers),
        &powered[..count],
        |address| {
            checked = Some(address);
            is_valid
        },
    );

    let is_present = target < count as u64;
    let is_online = is_present && powered[target as usize];
    let is_cpu_on = matches!(function, 0x8400_0003 | 0xc400_0003);
    assert!(checked == (is_cpu_on && is_present && !is_online).then_some(entry));
    let is_supported = matches!(
        target,
        0x8400_0000 | 0x8400_0002..=0x8400_0004 | 0xc400_0003..=0xc400_0004 | 0x8400_0008..=0x8400_000a
    );
    let expected = match function {
        0x8400_0000 => Return(0x0001_0000),
        0x8400_0002 => PowerOffCaller,
        0x8400_0003 | 0xc400_0003 => {
            if !is_present {
                Return(-3)
            } else if is_online {
                Return(-4)
            } else if !is_valid {
                Return(-2)
            } else {
                StartCpu {
                    target: target as usize,
                    entry,
                    context,
                }
            }
        }
        0x8400_0004 | 0xc400_0004 => {
            if entry != 0 {
                Return(-2)
            } else if !is_present {
                Return(-3)
            } else {
                Return(if is_online { 0 } else { 1 })
            }
        }
        0x8400_0008 | 0x8400_0009 => StopMachine,
        0x8400_000a if is_supported => Return(0),
        _ => Return(-1),
    };
    assert!(action == expected);
    kani::cover!(matches!(action, StartCpu { target: 0, .. }));
    kani::cover!(matches!(action, StartCpu { target, .. } if target == powered.len() - 1));
    kani::cover!(action == Return(-4));
    kani::cover!(action == Return(-3));
    kani::cover!(action == Return(-2) && checked.is_some());
    kani::cover!(action == StopMachine);
    kani::cover!(action == Return(0));
}

/// Only HVC and decodable data aborts can resume. Stores read and mask the source register,
/// loads extend to the destination width, and neither touches register 31.
#[kani::proof]
#[kani::unwind(6)]
fn mmio_aborts_check_register_access() {
    let syndrome: u64 = kani::any();
    let exception = (syndrome >> 26) & 0x3f;
    let width: u8 = [1, 2, 4, 8][((syndrome >> 22) & 3) as usize];
    let is_64_bit = syndrome & (1 << 15) != 0;
    let is_valid =
        matches!(exception, 0x24 | 0x25) && syndrome & (1 << 24) != 0 && (is_64_bit || width != 8);
    let access = ArmMmioAccess::decode(syndrome);
    assert!(matches!(access, Ok(None)) == (exception == 0x16));
    assert!(matches!(access, Ok(Some(_))) == is_valid);
    let expected_error = match exception {
        0x16 => None,
        0x24 | 0x25 if is_valid => None,
        0x24 | 0x25 => Some(ArmMmioError::UndecodableDataAbort(syndrome)),
        _ => Some(ArmMmioError::UnexpectedException(syndrome)),
    };
    assert!(access.err() == expected_error);
    kani::cover!(matches!(access, Err(ArmMmioError::UndecodableDataAbort(_))));
    kani::cover!(matches!(access, Err(ArmMmioError::UnexpectedException(_))));
    kani::cover!(matches!(access, Ok(None)));
    let Ok(Some(access)) = access else {
        return;
    };

    let register = ((syndrome >> 16) & 31) as u8;
    let is_store = syndrome & (1 << 6) != 0;
    let [address, data]: [u64; 2] = kani::any();
    let mut source = None;
    let exit = access
        .exit(address, |index| {
            source = Some(index);
            Ok::<_, ()>(data)
        })
        .unwrap();
    assert!(source == (is_store && register != 31).then_some(register));

    let mask = ((1_u128 << (u32::from(width) * 8)) - 1) as u64;
    let low = data & mask;
    let resume = access.complete(VcpuAction::Reenter);
    let load = access.complete(VcpuAction::MmioRead(data));
    if is_store {
        let value = if register == 31 { 0 } else { low };
        let write = MmioWrite {
            address,
            width,
            value,
        };
        assert!(exit == VcpuExit::MmioWrite(write));
        let done = resume.unwrap();
        assert!(done.value == 0 && done.register.is_none());
        assert!(
            load == Err(ArmMmioError::UnexpectedCompletion(VcpuAction::MmioRead(
                data
            )))
        );
        kani::cover!(register == 31);
        kani::cover!(register < 31 && value != 0);
    } else {
        assert!(exit == VcpuExit::MmioRead(MmioRead { address, width }));
        assert!(resume == Err(ArmMmioError::UnexpectedCompletion(VcpuAction::Reenter)));
        let is_signed = syndrome & (1 << 21) != 0;
        let is_negative = is_signed && low > (mask >> 1);
        let extended = if is_negative { low | !mask } else { low };
        let expected = if is_64_bit {
            extended
        } else {
            extended & 0xffff_ffff
        };
        let write = load.unwrap();
        assert!(write.register == (register != 31).then_some(register));
        assert!(write.value == expected);
        kani::cover!(register == 31);
        kani::cover!(is_negative && !is_64_bit);
        kani::cover!(is_negative && is_64_bit);
    }
}
