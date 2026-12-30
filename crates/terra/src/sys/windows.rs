//! Windows host operations.

#![allow(unsafe_code)]

use super::SignalResult;
use std::fs::File;
use std::io::{Error, Result};
use std::os::windows::io::{AsHandle, AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::Path;
use std::process::Command;
use terra_platform::process;
use terra_platform::process::{VmChildGuard, supervise_vm_child};
use windows_sys::Win32::Foundation::{FILETIME, HANDLE, STILL_ACTIVE};
use windows_sys::Win32::System::Threading::{
    GetExitCodeProcess, GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    PROCESS_TERMINATE, TerminateProcess,
};

/// Max usable `AF_UNIX` socket path length: `uds_windows` refuses a path that
/// fills `sun_path`'s 108 bytes, as Unix does.
pub const MAX_SOCK_PATH: usize = 107;

pub fn try_lock_run(path: &Path) -> std::result::Result<File, std::fs::TryLockError> {
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    use windows_sys::Win32::Foundation::ERROR_SHARING_VIOLATION;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_DELETE,
        FILE_SHARE_READ,
    };

    let file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .map_err(|error| {
            if error.raw_os_error() == Some(ERROR_SHARING_VIOLATION.cast_signed()) {
                std::fs::TryLockError::WouldBlock
            } else {
                std::fs::TryLockError::Error(error)
            }
        })?;
    let metadata = file.metadata().map_err(std::fs::TryLockError::Error)?;
    if !metadata.is_file() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(std::fs::TryLockError::Error(Error::other(
            "run lock must be a regular file",
        )));
    }
    Ok(file)
}

pub fn host_addresses() -> Result<Vec<std::net::IpAddr>> {
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
    use windows_sys::Win32::Foundation::{ERROR_BUFFER_OVERFLOW, NO_ERROR};
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        GetAdaptersAddresses, IP_ADAPTER_ADDRESSES_LH,
    };
    use windows_sys::Win32::Networking::WinSock::{
        AF_INET, AF_INET6, AF_UNSPEC, SOCKADDR_IN, SOCKADDR_IN6,
    };

    let mut bytes = 15 * 1024_u32;
    loop {
        let words = usize::try_from(bytes)
            .unwrap_or(0)
            .div_ceil(std::mem::size_of::<IP_ADAPTER_ADDRESSES_LH>());
        let mut buffer =
            Vec::<std::mem::MaybeUninit<IP_ADAPTER_ADDRESSES_LH>>::with_capacity(words);
        let allocated = words.saturating_mul(std::mem::size_of::<IP_ADAPTER_ADDRESSES_LH>());
        bytes = u32::try_from(allocated).unwrap_or(u32::MAX);
        // SAFETY: `buffer` is aligned for the adapter structure and has the capacity advertised in `bytes`.
        let status = unsafe {
            GetAdaptersAddresses(
                u32::from(AF_UNSPEC),
                0,
                std::ptr::null(),
                buffer.as_mut_ptr().cast(),
                &raw mut bytes,
            )
        };
        if status == ERROR_BUFFER_OVERFLOW {
            continue;
        }
        if status != NO_ERROR {
            return Err(Error::from_raw_os_error(
                i32::try_from(status).unwrap_or(i32::MAX),
            ));
        }
        let mut addresses = Vec::new();
        let mut adapter = buffer.as_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
        while !adapter.is_null() {
            // SAFETY: the linked list is contained in the successfully initialized API buffer.
            let mut unicast = unsafe { (*adapter).FirstUnicastAddress };
            while !unicast.is_null() {
                // SAFETY: each unicast node and socket address is initialized by the API.
                let socket = unsafe { (*unicast).Address.lpSockaddr };
                if !socket.is_null() {
                    // SAFETY: the socket's family selects its concrete layout.
                    let address = unsafe {
                        match (*socket).sa_family {
                            AF_INET => Some(IpAddr::V4(Ipv4Addr::from(u32::from_be(
                                socket
                                    .cast::<SOCKADDR_IN>()
                                    .read_unaligned()
                                    .sin_addr
                                    .S_un
                                    .S_addr,
                            )))),
                            AF_INET6 => Some(IpAddr::V6(Ipv6Addr::from(
                                socket
                                    .cast::<SOCKADDR_IN6>()
                                    .read_unaligned()
                                    .sin6_addr
                                    .u
                                    .Byte,
                            ))),
                            _ => None,
                        }
                    };
                    if let Some(address) = address {
                        addresses.push(address.to_canonical());
                    }
                }
                // SAFETY: the linked list is initialized by the API.
                unicast = unsafe { (*unicast).Next };
            }
            // SAFETY: the linked list is initialized by the API.
            adapter = unsafe { (*adapter).Next };
        }
        addresses.sort_unstable();
        addresses.dedup();
        return Ok(addresses);
    }
}

pub fn restrict_new_files() {}

/// Windows keeps only the read-only bit, which no umask clears.
pub(crate) const fn person_umask() -> u32 {
    0
}

pub fn set_open_file_mode(file: &File, mode: u32) -> Result<()> {
    let mut permissions = file.metadata()?.permissions();
    permissions.set_readonly(mode & 0o200 == 0);
    file.set_permissions(permissions)
}

pub fn make_sparse(file: &File) -> Result<()> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::IO::DeviceIoControl;
    use windows_sys::Win32::System::Ioctl::FSCTL_SET_SPARSE;

    let mut returned = 0;
    // SAFETY: `file` supplies a live synchronous handle, and the null buffers match FSCTL_SET_SPARSE.
    win_ok(unsafe {
        DeviceIoControl(
            file.as_raw_handle(),
            FSCTL_SET_SPARSE,
            std::ptr::null(),
            0,
            std::ptr::null_mut(),
            0,
            &raw mut returned,
            std::ptr::null_mut(),
        )
    })
}

pub fn allocated_size(path: &Path, metadata: &std::fs::Metadata) -> u64 {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::{GetLastError, NO_ERROR};
    use windows_sys::Win32::Storage::FileSystem::{GetCompressedFileSizeW, INVALID_FILE_SIZE};

    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut high = 0u32;
    // SAFETY: `wide` is null-terminated and `high` is a valid writable pointer.
    let low = unsafe { GetCompressedFileSizeW(wide.as_ptr(), &raw mut high) };
    if low == INVALID_FILE_SIZE {
        // SAFETY: reading thread-local Win32 error code.
        let err = unsafe { GetLastError() };
        if err != NO_ERROR {
            return metadata.len();
        }
    }
    (u64::from(high) << 32) | u64::from(low)
}

pub(crate) fn supervise_supervisor_child(
    command: &mut Command,
    die_with_parent: bool,
) -> Result<Option<VmChildGuard>> {
    supervise_vm_child(command, die_with_parent)
}

pub(crate) fn pass_listener(
    command: &mut Command,
    listener: &terra_platform::local_socket::LocalListener,
    target: i32,
) -> Result<terra_platform::local_socket::LocalListener> {
    use std::os::windows::io::AsRawSocket;
    let inherited = listener.try_clone()?;
    process::pass_handle(
        command,
        inherited.as_raw_socket() as HANDLE,
        process::handle_variable(&process::LISTENER_HANDLE_VARIABLES, target)?,
    )?;
    Ok(inherited)
}

pub(crate) fn claim_listener(
    target: i32,
    expected: &Path,
) -> Result<terra_platform::local_socket::LocalListener> {
    use std::os::windows::io::FromRawSocket;
    let socket = process::claim_socket(process::handle_variable(
        &process::LISTENER_HANDLE_VARIABLES,
        target,
    )?)?;
    // SAFETY: the whitelisted launcher transfers this prebound listener exclusively to the worker.
    let listener = unsafe { terra_platform::local_socket::LocalListener::from_raw_socket(socket) };
    if listener.local_addr()?.as_pathname() != Some(expected) {
        return Err(Error::other("inherited listener does not match its grant"));
    }
    Ok(listener)
}

pub fn pass_lock(command: &mut Command, lock: &File) -> Result<File> {
    use std::os::windows::io::AsRawHandle;
    let inherited = lock.try_clone()?;
    process::pass_handle(
        command,
        inherited.as_raw_handle(),
        process::LOCK_HANDLE_VARIABLE,
    )?;
    Ok(inherited)
}

pub fn claim_inherited_lock(expected: &Path) -> Option<File> {
    let raw = process::inherited_handle(process::LOCK_HANDLE_VARIABLE).ok()??;
    if !file_handle_matches_path(raw, expected) {
        return None;
    }
    // SAFETY: `pass_lock` marked precisely this live file handle inheritable for this child.
    let file = unsafe { File::from_raw_handle(raw) };
    // Subsequent child processes must not inherit the run lock.
    process::set_inheritable(raw, false).ok()?;
    Some(file)
}

pub fn holds_run_lock(path: &Path) -> Result<bool> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Foundation::ERROR_SHARING_VIOLATION;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    };

    match std::fs::OpenOptions::new()
        .write(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .open(path)
    {
        Ok(_) => Ok(false),
        Err(error) if error.raw_os_error() == Some(ERROR_SHARING_VIOLATION.cast_signed()) => {
            Ok(true)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

pub fn find_terminating_signal(_status: std::process::ExitStatus) -> Option<i32> {
    None
}

pub fn read_process_start_time(pid: u32) -> Option<u64> {
    with_process(
        pid,
        PROCESS_QUERY_LIMITED_INFORMATION,
        read_process_handle_start_time,
    )
    .flatten()
}

fn read_process_handle_start_time(process: *mut std::ffi::c_void) -> Option<u64> {
    let mut created = FILETIME::default();
    let mut exited = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    // SAFETY: `process` is open and every FILETIME pointer is writable.
    let ok = unsafe {
        GetProcessTimes(
            process,
            &raw mut created,
            &raw mut exited,
            &raw mut kernel,
            &raw mut user,
        )
    };
    (ok != 0).then(|| u64::from(created.dwLowDateTime) | (u64::from(created.dwHighDateTime) << 32))
}

pub fn terminate_process(pid: u32, published_start_time: Option<u64>) -> Result<SignalResult> {
    let rights = PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_TERMINATE;
    let Some(result) = with_process(pid, rights, |process| {
        let mut exit = 0;
        // SAFETY: `process` is an open process handle and `exit` is writable.
        win_ok(unsafe { GetExitCodeProcess(process, &raw mut exit) })?;
        if exit != STILL_ACTIVE as u32 {
            return Ok(SignalResult::IdentityUnknown);
        }
        if published_start_time
            .is_none_or(|published| read_process_handle_start_time(process) != Some(published))
        {
            return Ok(SignalResult::IdentityUnknown);
        }
        // SAFETY: `process` has PROCESS_TERMINATE access and its identity was verified through this handle.
        if unsafe { TerminateProcess(process, 1) } == 0 {
            return Err(Error::last_os_error());
        }
        Ok(SignalResult::Sent)
    }) else {
        return Ok(SignalResult::IdentityUnknown);
    };
    result
}

// Retained through process exit so console callbacks cannot race socket reuse.
static STOP_SOCKET: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(u64::MAX);
static STOP_REQUESTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn send_stop() {
    use std::sync::atomic::Ordering;
    use windows_sys::Win32::Networking::WinSock::{INVALID_SOCKET, send};

    let Ok(socket) = usize::try_from(STOP_SOCKET.swap(u64::MAX, Ordering::SeqCst)) else {
        return;
    };
    if socket != INVALID_SOCKET {
        let byte = [terra_protocol::STOP_SIGNAL];
        // SAFETY: the retained socket stays open through process exit, and byte has the stated length.
        let _ = unsafe { send(socket, byte.as_ptr(), 1, 0) };
    }
}

pub fn register_stop_channel(channel: terra_platform::local_socket::LocalStream) {
    use std::os::windows::io::IntoRawSocket;
    use std::sync::atomic::Ordering;

    STOP_SOCKET.store(channel.into_raw_socket(), Ordering::SeqCst);
    if STOP_REQUESTED.load(Ordering::SeqCst) {
        send_stop();
    }
}

extern "system" fn handle_console_control(event: u32) -> i32 {
    use std::sync::atomic::Ordering;
    use windows_sys::Win32::System::Console::{CTRL_BREAK_EVENT, CTRL_C_EVENT};

    if !matches!(event, CTRL_C_EVENT | CTRL_BREAK_EVENT) {
        return 0;
    }
    STOP_REQUESTED.store(true, Ordering::SeqCst);
    send_stop();
    1
}

pub fn install_stop_signal_handlers() {
    use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;

    // SAFETY: the callback has the required ABI and remains available through process exit.
    if let Err(error) = win_ok(unsafe { SetConsoleCtrlHandler(Some(handle_console_control), 1) }) {
        log::warn!("could not install console stop handler: {error}");
    }
}

pub fn is_host_root() -> bool {
    false
}

fn with_process<T>(pid: u32, rights: u32, f: impl FnOnce(*mut std::ffi::c_void) -> T) -> Option<T> {
    if pid == 0 {
        return None;
    }
    // SAFETY: OpenProcess takes a numeric PID and returns either null or an owned handle.
    let process = unsafe { OpenProcess(rights, 0, pid) };
    if process.is_null() {
        return None;
    }
    // SAFETY: OpenProcess returned this owned process handle.
    let process = unsafe { OwnedHandle::from_raw_handle(process) };
    Some(f(process.as_raw_handle()))
}

pub(crate) fn file_handle_matches_path(handle: *mut std::ffi::c_void, expected: &Path) -> bool {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };

    let Ok(expected) = File::open(expected) else {
        return false;
    };
    let mut inherited = BY_HANDLE_FILE_INFORMATION::default();
    let mut wanted = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: both handles are live for these calls and outputs are writable.
    unsafe {
        GetFileInformationByHandle(handle, &raw mut inherited) != 0
            && GetFileInformationByHandle(expected.as_raw_handle(), &raw mut wanted) != 0
            && inherited.dwVolumeSerialNumber == wanted.dwVolumeSerialNumber
            && inherited.nFileIndexHigh == wanted.nFileIndexHigh
            && inherited.nFileIndexLow == wanted.nFileIndexLow
    }
}

/// Opened as its own reparse point, a cloud placeholder or deduplicated file bypasses the filter
/// that supplies its data and reads as its local stub, so a non-surrogate reparse point is
/// reopened normally and matched by file identity.
pub(crate) fn open_regular_file_for_read_no_follow(path: &Path) -> Result<File> {
    use std::os::windows::fs::MetadataExt as _;
    use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;

    let file = super::open_regular_file_no_follow(path, std::fs::OpenOptions::new().read(true))?;
    if file.metadata()?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0 {
        return Ok(file);
    }
    let expected = terra_platform::filesystem::share::file_identity(&file)?;
    let reopened = terra_platform::filesystem::open_regular_file(path)?;
    if terra_platform::filesystem::share::file_identity(&reopened)? != expected {
        return Err(Error::other("file changed while opening"));
    }
    Ok(reopened)
}

/// Windows keeps no executable bit.
pub(crate) const fn is_executable(_metadata: &std::fs::Metadata) -> bool {
    false
}

/// The console in raw mode; dropping it restores the earlier mode.
pub struct RawTerminal {
    console: File,
    earlier_mode: u32,
}

impl RawTerminal {
    pub fn enable() -> Result<Self> {
        use windows_sys::Win32::System::Console::{
            ENABLE_ECHO_INPUT, ENABLE_LINE_INPUT, ENABLE_PROCESSED_INPUT,
            ENABLE_VIRTUAL_TERMINAL_INPUT,
        };

        let console = open_console_input()?;
        let earlier_mode = read_console_mode(console.as_raw_handle())?;
        let terminal = Self {
            console,
            earlier_mode,
        };
        set_console_mode_with_optional_flag(
            terminal.console.as_raw_handle(),
            earlier_mode & !(ENABLE_LINE_INPUT | ENABLE_ECHO_INPUT | ENABLE_PROCESSED_INPUT),
            ENABLE_VIRTUAL_TERMINAL_INPUT,
        )?;
        Ok(terminal)
    }
}

impl Drop for RawTerminal {
    fn drop(&mut self) {
        let _ = set_console_mode(self.console.as_raw_handle(), self.earlier_mode);
    }
}

/// Windows can apply a mode it reports as refused, so a refused flag is always taken back.
fn set_console_mode_with_optional_flag(console: HANDLE, mode: u32, flag: u32) -> Result<()> {
    set_console_mode(console, mode | flag).or_else(|_| set_console_mode(console, mode))
}

fn open_console_input() -> Result<File> {
    File::options().read(true).write(true).open("CONIN$")
}

fn read_console_mode(console: HANDLE) -> Result<u32> {
    use windows_sys::Win32::System::Console::GetConsoleMode;

    let mut mode = 0;
    // SAFETY: `mode` is a writable local, and Windows refuses a handle that is not a console.
    win_ok(unsafe { GetConsoleMode(console, &raw mut mode) })?;
    Ok(mode)
}

fn set_console_mode(console: HANDLE, mode: u32) -> Result<()> {
    use windows_sys::Win32::System::Console::SetConsoleMode;

    // SAFETY: the call takes no pointers, and Windows refuses a handle that is not a console.
    win_ok(unsafe { SetConsoleMode(console, mode) })
}

/// Waits for a read on `input` to return without blocking, and answers whether it would. The wait
/// takes at most [`POLL`](super::POLL), except on a pipe: Windows has no timed wait for those.
pub fn wait_for_input(input: &(impl AsHandle + AsRawHandle)) -> bool {
    if !input_is_ready(input) {
        wait_for_input_change(input);
    }
    input_is_ready(input)
}

fn wait_for_input_change(input: &(impl AsHandle + AsRawHandle)) {
    use std::io::Read as _;
    use windows_sys::Win32::Foundation::WAIT_FAILED;
    use windows_sys::Win32::System::Console::GetNumberOfConsoleInputEvents;
    use windows_sys::Win32::System::Threading::WaitForSingleObject;

    let handle = input.as_raw_handle();
    let mut events = 0;
    // SAFETY: input owns this handle for the duration of the calls and the count is a writable
    // local.
    let has_waited = unsafe {
        if GetNumberOfConsoleInputEvents(handle, &raw mut events) != 0 {
            // A console stays signaled while it holds an unfinished line, so that case sleeps.
            events == 0 && WaitForSingleObject(handle, super::POLL.subsec_millis()) != WAIT_FAILED
        } else {
            // An empty read returns once the pipe has data or closes, and takes none of the data.
            input
                .as_handle()
                .try_clone_to_owned()
                .and_then(|pipe| File::from(pipe).read(&mut []))
                .is_ok()
        }
    };
    if !has_waited {
        std::thread::sleep(super::POLL);
    }
}

/// Whether a read on `input` would return without blocking.
pub fn input_is_ready(input: &impl AsRawHandle) -> bool {
    use windows_sys::Win32::Foundation::{
        ERROR_BROKEN_PIPE, ERROR_PIPE_NOT_CONNECTED, GetLastError,
    };
    use windows_sys::Win32::Storage::FileSystem::{FILE_TYPE_DISK, FILE_TYPE_PIPE, GetFileType};
    use windows_sys::Win32::System::Console::GetNumberOfConsoleInputEvents;
    use windows_sys::Win32::System::Pipes::PeekNamedPipe;

    let handle = input.as_raw_handle();
    // SAFETY: input owns this handle for the duration of the probe and all output pointers are
    // writable locals.
    unsafe {
        let file_type = GetFileType(handle);
        if file_type == FILE_TYPE_DISK {
            return true;
        }
        if file_type == FILE_TYPE_PIPE {
            let mut available = 0;
            let succeeded = PeekNamedPipe(
                handle,
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
                &raw mut available,
                std::ptr::null_mut(),
            ) != 0;
            return if succeeded {
                available > 0
            } else {
                matches!(GetLastError(), ERROR_BROKEN_PIPE | ERROR_PIPE_NOT_CONNECTED)
            };
        }
        let mut events = 0;
        if GetNumberOfConsoleInputEvents(handle, &raw mut events) == 0 {
            return true;
        }
        events > 0 && console_read_would_return(handle)
    }
}

const CONSOLE_BATCH_RECORDS: u32 = 128;

/// Discards the leading records a console read skips, then answers whether the read returns
/// without waiting for more keys; a blocked read would take keys typed after the session ended.
fn console_read_would_return(handle: HANDLE) -> bool {
    use windows_sys::Win32::System::Console::{
        ENABLE_LINE_INPUT, GetConsoleMode, INPUT_RECORD, PeekConsoleInputW, ReadConsoleInputW,
    };

    let mut mode = 0;
    let mut records = [INPUT_RECORD::default(); CONSOLE_BATCH_RECORDS as usize];
    let mut peeked = 0;
    // SAFETY: the mode and count are writable locals, and the record buffer holds the length
    // reported to Windows.
    unsafe {
        if GetConsoleMode(handle, &raw mut mode) == 0
            || PeekConsoleInputW(
                handle,
                records.as_mut_ptr(),
                CONSOLE_BATCH_RECORDS,
                &raw mut peeked,
            ) == 0
        {
            return true;
        }
    }
    let records = &records[..peeked as usize];
    let skipped = records
        .iter()
        .take_while(|record| typed_character(record).is_none())
        .count();
    if let Ok(skipped @ 1..) = u32::try_from(skipped) {
        let mut discarded = 0;
        let mut scratch = [INPUT_RECORD::default(); CONSOLE_BATCH_RECORDS as usize];
        // SAFETY: the scratch buffer holds `skipped` records, which are the leading records
        // the peek just returned and which a console read would skip.
        unsafe {
            ReadConsoleInputW(handle, scratch.as_mut_ptr(), skipped, &raw mut discarded);
        }
    }
    console_records_complete_a_read(&records[skipped..], mode & ENABLE_LINE_INPUT != 0)
}

/// Reads what `stdin` holds; empty at its end, which a raw console never reaches: see
/// `a_raw_console_read_returns_every_typed_character`.
pub fn read_input(stdin: &mut std::io::StdinLock<'_>) -> Result<Vec<u8>> {
    use windows_sys::Win32::System::Console::ENABLE_LINE_INPUT;

    let handle = stdin.as_raw_handle();
    match read_console_mode(handle) {
        Ok(mode) if mode & ENABLE_LINE_INPUT == 0 => read_raw_console(handle),
        _ => super::read_buffered_input(stdin),
    }
}

fn read_raw_console(console: HANDLE) -> Result<Vec<u8>> {
    use windows_sys::Win32::System::Console::{INPUT_RECORD, ReadConsoleInputW};

    const HIGH_SURROGATES: std::ops::Range<u16> = 0xD800..0xDC00;
    let mut characters = Vec::new();
    while characters
        .last()
        .is_none_or(|last| HIGH_SURROGATES.contains(last))
    {
        let mut records = [INPUT_RECORD::default(); CONSOLE_BATCH_RECORDS as usize];
        let mut read = 0;
        // SAFETY: the record buffer holds the length reported to Windows, and the count is a
        // writable local.
        win_ok(unsafe {
            ReadConsoleInputW(
                console,
                records.as_mut_ptr(),
                CONSOLE_BATCH_RECORDS,
                &raw mut read,
            )
        })?;
        for record in &records[..read as usize] {
            if let Some(character) = typed_character(record) {
                // SAFETY: only a KEY_EVENT record, which carries a KEY_EVENT_RECORD, types.
                let presses = unsafe { record.Event.KeyEvent.wRepeatCount }.max(1);
                characters.extend(std::iter::repeat_n(character, presses.into()));
            }
        }
    }
    Ok(String::from_utf16_lossy(&characters).into_bytes())
}

/// `None` for every record that types nothing.
fn typed_character(record: &windows_sys::Win32::System::Console::INPUT_RECORD) -> Option<u16> {
    use windows_sys::Win32::System::Console::{KEY_EVENT, LEFT_CTRL_PRESSED, RIGHT_CTRL_PRESSED};
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{VK_MENU, VK_SHIFT};

    if u32::from(record.EventType) != KEY_EVENT {
        return None;
    }
    // SAFETY: a KEY_EVENT record carries a KEY_EVENT_RECORD, whose character is a UTF-16 unit.
    let (key, character) = unsafe {
        let key = record.Event.KeyEvent;
        (key, key.uChar.UnicodeChar)
    };
    // The console queues Ctrl+Space as a NUL on a made-up key, which has no scan code.
    let is_nul = key.wVirtualScanCode == 0
        && key.dwControlKeyState & (LEFT_CTRL_PRESSED | RIGHT_CTRL_PRESSED) != 0
        && !(VK_SHIFT..=VK_MENU).contains(&key.wVirtualKeyCode);
    // Releasing Alt types the character composed on the numeric keypad (Alt+64 for `@`).
    let can_type = key.bKeyDown != 0 || key.wVirtualKeyCode == VK_MENU;
    (can_type && (character != 0 || is_nul)).then_some(character)
}

fn console_records_complete_a_read(
    records: &[windows_sys::Win32::System::Console::INPUT_RECORD],
    is_line_input: bool,
) -> bool {
    const CARRIAGE_RETURN: u16 = b'\r' as u16;
    records
        .iter()
        .filter_map(typed_character)
        .any(|character| !is_line_input || character == CARRIAGE_RETURN)
}

fn win_ok(ok: i32) -> Result<()> {
    (ok != 0).ok_or_else(Error::last_os_error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::windows::fs::MetadataExt;
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_SPARSE_FILE;

    fn console_record(
        event_type: u32,
        is_down: bool,
        character: u16,
    ) -> windows_sys::Win32::System::Console::INPUT_RECORD {
        use windows_sys::Win32::System::Console::{INPUT_RECORD, INPUT_RECORD_0, KEY_EVENT_RECORD};

        let mut key = KEY_EVENT_RECORD {
            bKeyDown: i32::from(is_down),
            ..KEY_EVENT_RECORD::default()
        };
        key.uChar.UnicodeChar = character;
        INPUT_RECORD {
            EventType: u16::try_from(event_type).unwrap(),
            Event: INPUT_RECORD_0 { KeyEvent: key },
        }
    }

    /// A fresh console window queues focus and mouse records, and a line-mode console holds typed
    /// keys until Enter; treating either as readable would block the stdin thread in a read that
    /// takes keys typed after `terra exec` ended.
    #[test]
    fn console_input_is_readable_only_when_a_read_would_return() {
        use windows_sys::Win32::System::Console::{
            FOCUS_EVENT, KEY_EVENT, LEFT_CTRL_PRESSED, MOUSE_EVENT,
        };
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::{VK_CONTROL, VK_MENU, VK_UP};

        let focus = console_record(FOCUS_EVENT, false, 0);
        let mouse = console_record(MOUSE_EVENT, false, 0);
        let typed = console_record(KEY_EVENT, true, u16::from(b'a'));
        let released = console_record(KEY_EVENT, false, u16::from(b'\r'));
        let shift = console_record(KEY_EVENT, true, 0);
        let mut ctrl = shift;
        ctrl.Event.KeyEvent.wVirtualKeyCode = VK_CONTROL;
        ctrl.Event.KeyEvent.dwControlKeyState = LEFT_CTRL_PRESSED;
        let mut ctrl_up = ctrl;
        ctrl_up.Event.KeyEvent.wVirtualKeyCode = VK_UP;
        ctrl_up.Event.KeyEvent.wVirtualScanCode = 0x48;
        let mut alt_released = console_record(KEY_EVENT, false, 0);
        alt_released.Event.KeyEvent.wVirtualKeyCode = VK_MENU;
        let mut alt_numpad_enter = console_record(KEY_EVENT, false, u16::from(b'\r'));
        alt_numpad_enter.Event.KeyEvent.wVirtualKeyCode = VK_MENU;
        let enter = console_record(KEY_EVENT, true, u16::from(b'\r'));

        for is_line_input in [true, false] {
            assert!(!console_records_complete_a_read(&[], is_line_input));
            assert!(!console_records_complete_a_read(
                &[focus, mouse, released, shift, ctrl, ctrl_up, alt_released],
                is_line_input
            ));
            assert!(console_records_complete_a_read(
                &[alt_numpad_enter],
                is_line_input
            ));
            assert!(console_records_complete_a_read(
                &[focus, enter],
                is_line_input
            ));
        }
        assert!(!console_records_complete_a_read(&[typed, typed], true));
        assert!(console_records_complete_a_read(&[typed], false));
    }

    #[test]
    fn input_readiness_accepts_redirected_files_and_pipe_eof() {
        use std::io::{Read as _, Write as _};
        use windows_sys::Win32::System::Pipes::CreatePipe;

        let mut file = tempfile::tempfile().unwrap();
        assert!(input_is_ready(&file));
        assert_eq!(file.read(&mut [0]).unwrap(), 0);

        let mut read_handle = std::ptr::null_mut();
        let mut write_handle = std::ptr::null_mut();
        // SAFETY: the writable outputs receive two handles owned by the returned files.
        let (mut reader, mut writer) = unsafe {
            assert_ne!(
                CreatePipe(
                    &raw mut read_handle,
                    &raw mut write_handle,
                    std::ptr::null(),
                    0
                ),
                0
            );
            (
                std::fs::File::from_raw_handle(read_handle),
                std::fs::File::from_raw_handle(write_handle),
            )
        };
        assert!(!input_is_ready(&reader));
        writer.write_all(b"x").unwrap();
        assert!(input_is_ready(&reader));
        assert_eq!(reader.read(&mut [0]).unwrap(), 1);
        drop(writer);
        assert!(input_is_ready(&reader));
        assert_eq!(reader.read(&mut [0]).unwrap(), 0);
    }

    /// Input that arrives during the wait ends it, instead of being noticed at the next check, and
    /// the wait leaves that input for the read.
    #[test]
    fn waiting_for_pipe_input_ends_when_it_arrives_and_takes_none_of_it() {
        use std::io::{Read as _, Write as _};

        const ROUNDS: u32 = 10;
        let (mut reader, mut writer) = std::io::pipe().unwrap();
        let (request_byte, requests) = std::sync::mpsc::channel();
        let writing = std::thread::spawn(move || {
            for () in requests {
                std::thread::sleep(std::time::Duration::from_millis(20));
                writer.write_all(b"x").unwrap();
            }
        });
        let started = std::time::Instant::now();
        for _ in 0..ROUNDS {
            request_byte.send(()).unwrap();
            while !wait_for_input(&reader) {}
            assert_eq!(reader.read(&mut [0; 2]).unwrap(), 1);
        }
        let elapsed = started.elapsed();
        assert!(elapsed < crate::sys::POLL * ROUNDS, "{elapsed:?}");
        drop(request_byte);
        writing.join().unwrap();
        while !wait_for_input(&reader) {}
        assert_eq!(reader.read(&mut [0]).unwrap(), 0);
    }

    /// Reruns the named test in a child with its own console, so its keys and modes reach no other
    /// test. Answers whether this process is that child.
    fn runs_in_its_own_console(test_name: &str) -> bool {
        use std::os::windows::process::CommandExt;
        use windows_sys::Win32::System::Threading::CREATE_NEW_CONSOLE;

        if std::env::var_os("TERRA_TEST_CONSOLE_INPUT").is_some() {
            return true;
        }
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                &format!("sys::imp::tests::{test_name}"),
                "--nocapture",
            ])
            .env("TERRA_TEST_CONSOLE_INPUT", "1")
            .creation_flags(CREATE_NEW_CONSOLE)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed;"));
        false
    }

    fn write_console_records(
        console: &File,
        records: &[windows_sys::Win32::System::Console::INPUT_RECORD],
    ) {
        use windows_sys::Win32::System::Console::WriteConsoleInputW;

        let mut written = 0;
        // SAFETY: the buffer holds the number of records reported to Windows.
        let result = unsafe {
            WriteConsoleInputW(
                console.as_raw_handle(),
                records.as_ptr(),
                u32::try_from(records.len()).unwrap(),
                &raw mut written,
            )
        };
        assert_ne!(result, 0);
    }

    #[test]
    fn waiting_for_console_input_ends_when_a_key_arrives() {
        use windows_sys::Win32::System::Console::{FOCUS_EVENT, KEY_EVENT};

        const ROUNDS: u32 = 10;
        if !runs_in_its_own_console("waiting_for_console_input_ends_when_a_key_arrives") {
            return;
        }
        let console = open_console_input().unwrap();
        set_console_mode(console.as_raw_handle(), 0).unwrap();
        let keyboard = console.try_clone().unwrap();
        let (request_key, requests) = std::sync::mpsc::channel();
        let typing = std::thread::spawn(move || {
            for () in requests {
                std::thread::sleep(std::time::Duration::from_millis(20));
                write_console_records(
                    &keyboard,
                    &[
                        console_record(FOCUS_EVENT, true, 0),
                        console_record(KEY_EVENT, true, u16::from(b'a')),
                    ],
                );
            }
        });
        let started = std::time::Instant::now();
        for _ in 0..ROUNDS {
            request_key.send(()).unwrap();
            while !wait_for_input(&console) {}
            let mut key = [windows_sys::Win32::System::Console::INPUT_RECORD::default()];
            let mut read = 0;
            // SAFETY: the buffer has the one record slot reported to Windows.
            let result = unsafe {
                windows_sys::Win32::System::Console::ReadConsoleInputW(
                    console.as_raw_handle(),
                    key.as_mut_ptr(),
                    1,
                    &raw mut read,
                )
            };
            assert_ne!(result, 0);
            assert_eq!(typed_character(&key[0]), Some(u16::from(b'a')));
        }
        let elapsed = started.elapsed();
        assert!(elapsed < crate::sys::POLL * ROUNDS, "{elapsed:?}");
        drop(request_key);
        typing.join().unwrap();
    }

    #[test]
    fn raw_mode_asks_for_key_sequences_and_restores_the_exact_earlier_mode() {
        use windows_sys::Win32::System::Console::{
            ENABLE_ECHO_INPUT, ENABLE_LINE_INPUT, ENABLE_PROCESSED_INPUT,
            ENABLE_VIRTUAL_TERMINAL_INPUT,
        };

        const COOKED: u32 = ENABLE_LINE_INPUT | ENABLE_ECHO_INPUT | ENABLE_PROCESSED_INPUT;
        if !runs_in_its_own_console(
            "raw_mode_asks_for_key_sequences_and_restores_the_exact_earlier_mode",
        ) {
            return;
        }
        let console = open_console_input().unwrap();
        let console = console.as_raw_handle();
        let default_mode = read_console_mode(console).unwrap();
        assert_eq!(default_mode & COOKED, COOKED);
        for earlier_mode in [
            default_mode & !ENABLE_VIRTUAL_TERMINAL_INPUT,
            default_mode | ENABLE_VIRTUAL_TERMINAL_INPUT,
            default_mode & !COOKED,
        ] {
            set_console_mode(console, earlier_mode).unwrap();
            let terminal = RawTerminal::enable().unwrap();
            assert_eq!(
                read_console_mode(console).unwrap(),
                earlier_mode & !COOKED | ENABLE_VIRTUAL_TERMINAL_INPUT
            );
            drop(terminal);
            assert_eq!(read_console_mode(console).unwrap(), earlier_mode);
        }
    }

    /// A legacy console refuses the flag for key sequences the way every console refuses an unknown
    /// one.
    #[test]
    fn a_refused_console_flag_leaves_the_mode_without_it() {
        const UNKNOWN_FLAG: u32 = 1 << 30;
        if !runs_in_its_own_console("a_refused_console_flag_leaves_the_mode_without_it") {
            return;
        }
        let console = open_console_input().unwrap();
        let console = console.as_raw_handle();
        assert!(set_console_mode(console, UNKNOWN_FLAG).is_err());
        set_console_mode_with_optional_flag(console, 0, UNKNOWN_FLAG).unwrap();
        assert_eq!(read_console_mode(console).unwrap(), 0);
    }

    /// Reads `length` bytes the way a session does, from a console that already holds the keys.
    fn read_typed_bytes(console: &File, length: usize) -> Vec<u8> {
        use windows_sys::Win32::System::Console::{STD_INPUT_HANDLE, SetStdHandle};

        // SAFETY: the console outlives every use of standard input in this child process.
        assert_ne!(
            unsafe { SetStdHandle(STD_INPUT_HANDLE, console.as_raw_handle()) },
            0
        );
        let mut stdin = std::io::stdin().lock();
        let deadline = crate::sys::deadline_after(std::time::Duration::from_secs(5));
        let mut typed = Vec::new();
        while typed.len() < length {
            assert!(std::time::Instant::now() < deadline, "only read {typed:?}");
            if wait_for_input(&stdin) {
                let input = read_input(&mut stdin).unwrap();
                assert!(!input.is_empty(), "input ended after {typed:?}");
                typed.extend(input);
            }
        }
        typed
    }

    /// Backspace would read as Ctrl+H, which deletes a word in the box, and Up would never be read.
    #[test]
    fn raw_mode_reads_special_keys_as_terminal_sequences() {
        use windows_sys::Win32::System::Console::KEY_EVENT;
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::{VK_BACK, VK_UP};

        if !runs_in_its_own_console("raw_mode_reads_special_keys_as_terminal_sequences") {
            return;
        }
        let console = open_console_input().unwrap();
        let _terminal = RawTerminal::enable().unwrap();
        for (virtual_key, character, sequence) in
            [(VK_BACK, 0x08, &b"\x7f"[..]), (VK_UP, 0, b"\x1b[A")]
        {
            let mut key = console_record(KEY_EVENT, true, character);
            key.Event.KeyEvent.wVirtualKeyCode = virtual_key;
            write_console_records(&console, &[key]);
            assert_eq!(read_typed_bytes(&console, sequence.len()), sequence);
        }
    }

    fn typed_records(text: &str) -> Vec<windows_sys::Win32::System::Console::INPUT_RECORD> {
        use windows_sys::Win32::System::Console::{KEY_EVENT, LEFT_CTRL_PRESSED};

        text.encode_utf16()
            .map(|unit| {
                let mut key = console_record(KEY_EVENT, true, unit);
                if unit == 0 {
                    key.Event.KeyEvent.wVirtualKeyCode = u16::from(b'2');
                    key.Event.KeyEvent.dwControlKeyState = LEFT_CTRL_PRESSED;
                }
                key
            })
            .collect()
    }

    /// std takes a Ctrl+Z that ends a console read as the end of the input, which would end all
    /// typing for the session, and drops one that follows other keys. A character composed on the
    /// numeric keypad comes with the release of Alt.
    #[test]
    fn a_raw_console_read_returns_every_typed_character() {
        use windows_sys::Win32::System::Console::KEY_EVENT;
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::VK_MENU;

        if !runs_in_its_own_console("a_raw_console_read_returns_every_typed_character") {
            return;
        }
        let console = open_console_input().unwrap();
        set_console_mode(console.as_raw_handle(), 0).unwrap();
        let pair_split_by_the_record_limit =
            "x".repeat(CONSOLE_BATCH_RECORDS as usize - 1) + "\u{1f600}";
        for typed in [
            "\x1a",
            "a\x1a",
            "\0",
            "\u{20ac}\u{1f600}",
            &pair_split_by_the_record_limit,
        ] {
            write_console_records(&console, &typed_records(typed));
            let read = read_typed_bytes(&console, typed.len());
            assert_eq!(String::from_utf8(read).unwrap(), typed);
        }
        let mut alt_released = console_record(KEY_EVENT, false, u16::from(b'@'));
        alt_released.Event.KeyEvent.wVirtualKeyCode = VK_MENU;
        write_console_records(&console, &[alt_released]);
        assert_eq!(read_typed_bytes(&console, 1), b"@");
    }

    #[test]
    fn detached_launch_keeps_startup_pipes_without_parent_console() {
        use std::io::{Read as _, Write as _};
        use std::os::windows::process::CommandExt;
        use std::process::Stdio;
        use windows_sys::Win32::System::Console::{
            CTRL_BREAK_EVENT, GenerateConsoleCtrlEvent, GetConsoleProcessList,
        };
        use windows_sys::Win32::System::Threading::CREATE_NEW_CONSOLE;

        let mut console_process = 0;
        // SAFETY: the buffer has the one process-ID slot reported to Windows.
        let console_processes = unsafe { GetConsoleProcessList(&raw mut console_process, 1) };
        let role = std::env::var("TERRA_TEST_DETACH_ROLE").ok();
        if role.as_deref() == Some("child") {
            assert_eq!(console_processes, 0);
            let mut input = String::new();
            std::io::stdin().read_to_string(&mut input).unwrap();
            assert_eq!(input, "startup input");
            std::io::stdout().write_all(b"startup output").unwrap();
            std::io::stderr().write_all(b"startup diagnostics").unwrap();
            return;
        }
        let mut command = Command::new(std::env::current_exe().unwrap());
        command.args([
            "--exact",
            "sys::imp::tests::detached_launch_keeps_startup_pipes_without_parent_console",
            "--nocapture",
        ]);
        let mut stop_receiver = None;
        if role.as_deref() == Some("parent") {
            assert_ne!(console_processes, 0);
            let (host, receiver) = terra_platform::local_socket::create_local_pair().unwrap();
            receiver
                .set_read_timeout(Some(std::time::Duration::from_secs(1)))
                .unwrap();
            register_stop_channel(host);
            stop_receiver = Some(receiver);
            install_stop_signal_handlers();
            command.env("TERRA_TEST_DETACH_ROLE", "child");
            assert!(supervise_vm_child(&mut command, false).unwrap().is_none());
            command.stdin(Stdio::piped());
        } else {
            command.env("TERRA_TEST_DETACH_ROLE", "parent");
            command.creation_flags(CREATE_NEW_CONSOLE);
        }
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = command.spawn().unwrap();
        if role.as_deref() == Some("parent") {
            // SAFETY: this subprocess owns an isolated console and installed a Ctrl+Break handler.
            assert_ne!(unsafe { GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, 0) }, 0);
            let mut stop = [0];
            stop_receiver
                .as_mut()
                .unwrap()
                .read_exact(&mut stop)
                .unwrap();
            assert_eq!(stop, [terra_protocol::STOP_SIGNAL]);
            child
                .stdin
                .take()
                .unwrap()
                .write_all(b"startup input")
                .unwrap();
        }
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed;"));
        if role.as_deref() == Some("parent") {
            assert!(
                String::from_utf8(output.stdout)
                    .unwrap()
                    .contains("startup output")
            );
            assert_eq!(output.stderr, b"startup diagnostics");
        }
    }

    #[test]
    fn console_interrupts_relay_one_stop_and_latch_before_registration() {
        use std::io::Read as _;
        use std::sync::atomic::Ordering;
        use terra_platform::local_socket::create_local_pair;
        use windows_sys::Win32::System::Console::{
            CTRL_BREAK_EVENT, CTRL_C_EVENT, CTRL_CLOSE_EVENT, CTRL_LOGOFF_EVENT,
            CTRL_SHUTDOWN_EVENT,
        };

        for event in [CTRL_CLOSE_EVENT, CTRL_LOGOFF_EVENT, CTRL_SHUTDOWN_EVENT] {
            assert_eq!(handle_console_control(event), 0);
            assert!(!STOP_REQUESTED.load(Ordering::SeqCst));
        }
        for event in [CTRL_C_EVENT, CTRL_BREAK_EVENT] {
            let (host, mut guest) = create_local_pair().unwrap();
            guest
                .set_read_timeout(Some(std::time::Duration::from_secs(1)))
                .unwrap();
            if event == CTRL_C_EVENT {
                assert_eq!(handle_console_control(event), 1);
                assert!(STOP_REQUESTED.load(Ordering::SeqCst));
            }
            register_stop_channel(host);
            assert_eq!(handle_console_control(event), 1);
            let mut byte = [0];
            guest.read_exact(&mut byte).unwrap();
            assert_eq!(byte, [terra_protocol::STOP_SIGNAL]);
            assert_eq!(handle_console_control(event), 1);
            guest
                .set_read_timeout(Some(std::time::Duration::from_millis(50)))
                .unwrap();
            assert!(guest.read_exact(&mut byte).is_err());
            STOP_REQUESTED.store(false, Ordering::SeqCst);
        }
    }

    #[test]
    fn a_sparse_file_keeps_the_sparse_attribute() {
        let file = tempfile::NamedTempFile::new().unwrap();
        make_sparse(file.as_file()).unwrap();
        assert_ne!(
            file.as_file().metadata().unwrap().file_attributes() & FILE_ATTRIBUTE_SPARSE_FILE,
            0
        );
    }

    #[test]
    fn the_handed_lock_handle_is_matched_by_identity() {
        let directory = tempfile::tempdir().unwrap();
        let lock_path = directory.path().join("terra.pid");
        let lock = try_lock_run(&lock_path).unwrap();
        let unrelated = tempfile::NamedTempFile::new().unwrap();
        assert!(file_handle_matches_path(lock.as_raw_handle(), &lock_path));
        assert!(!file_handle_matches_path(std::ptr::null_mut(), &lock_path));
        assert!(!file_handle_matches_path(INVALID_HANDLE_VALUE, &lock_path));
        assert!(!file_handle_matches_path(
            unrelated.as_file().as_raw_handle(),
            &lock_path
        ));
    }

    #[test]
    fn run_locks_reject_symlink_redirection() {
        let directory = tempfile::tempdir().unwrap();
        let redirected = directory.path().join("outside");
        let lock_path = directory.path().join("terra.pid");
        std::fs::write(&redirected, b"original").unwrap();
        std::os::windows::fs::symlink_file(&redirected, &lock_path).unwrap();
        assert!(try_lock_run(&lock_path).is_err());
        assert_eq!(std::fs::read(&redirected).unwrap(), b"original");
        std::fs::remove_file(&redirected).unwrap();
        assert!(try_lock_run(&lock_path).is_err());
        assert!(!redirected.exists());
    }
}
