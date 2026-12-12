//! Windows-specific plumbing for the terminal preview. Do not silently relax
//! the Unix build's private-home, hidden-input, or process-tree guarantees.
use anyhow::{Context, Result, bail, ensure};
use std::ffi::{CStr, c_void};
use std::fs;
use std::io;
use std::mem::size_of;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::ptr::{null, null_mut};
use windows_sys::Win32::Foundation::{
    ERROR_BROKEN_PIPE, ERROR_NO_DATA, HANDLE, INVALID_HANDLE_VALUE, LocalFree, SYSTEMTIME,
};
use windows_sys::Win32::Security::Authorization::{GetNamedSecurityInfoW, SE_FILE_OBJECT};
use windows_sys::Win32::Security::{
    ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, CreateWellKnownSid, DACL_SECURITY_INFORMATION, EqualSid,
    GetAce, GetTokenInformation, OWNER_SECURITY_INFORMATION, PSID, TOKEN_QUERY, TOKEN_USER,
    TokenUser, WELL_KNOWN_SID_TYPE, WinBuiltinAdministratorsSid, WinLocalSystemSid,
};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, FILE_FLAG_OPEN_REPARSE_POINT, GetFileInformationByHandle,
    ReplaceFileW,
};
use windows_sys::Win32::System::Console::{ENABLE_ECHO_INPUT, GetConsoleMode, SetConsoleMode};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, TerminateJobObject,
};
use windows_sys::Win32::System::Pipes::PeekNamedPipe;
use windows_sys::Win32::System::SystemInformation::{GetLocalTime, GetSystemTime};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetProcessIdOfThread, OpenProcessToken, OpenThread, ResumeThread,
    THREAD_QUERY_LIMITED_INFORMATION, THREAD_SUSPEND_RESUME,
};
use windows_sys::Win32::System::Time::{GetTimeZoneInformation, TIME_ZONE_INFORMATION};

fn checked(value: i32) -> io::Result<()> {
    if value == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

struct SecurityDescriptor(*mut c_void);
impl Drop for SecurityDescriptor {
    fn drop(&mut self) {
        unsafe {
            LocalFree(self.0);
        }
    }
}

fn current_user() -> Result<Vec<usize>> {
    let mut handle: HANDLE = null_mut();
    unsafe {
        checked(OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_QUERY,
            &mut handle,
        ))?;
        let token = OwnedHandle::from_raw_handle(handle);
        let mut size = 0;
        GetTokenInformation(token.as_raw_handle(), TokenUser, null_mut(), 0, &mut size);
        ensure!(size > 0, "Cannot read Windows user identity");
        let mut buf = vec![0usize; (size as usize).div_ceil(size_of::<usize>())];
        checked(GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            buf.as_mut_ptr().cast(),
            size,
            &mut size,
        ))?;
        Ok(buf)
    }
}

fn well_known(kind: WELL_KNOWN_SID_TYPE) -> Result<[u32; 18]> {
    let mut sid = [0u32; 18];
    let mut size = size_of::<[u32; 18]>() as u32;
    unsafe {
        checked(CreateWellKnownSid(
            kind,
            null_mut(),
            sid.as_mut_ptr().cast(),
            &mut size,
        ))?;
    }
    Ok(sid)
}

pub(crate) fn ordinary(metadata: &fs::Metadata) -> bool {
    metadata.file_attributes() & 0x400 == 0 // FILE_ATTRIBUTE_REPARSE_POINT
}

pub(crate) fn check_owner(path: &Path, require_private: bool) -> Result<bool> {
    let metadata = fs::symlink_metadata(path)?;
    if !ordinary(&metadata) {
        return Ok(false);
    }
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    let mut owner: PSID = null_mut();
    let mut acl: *mut ACL = null_mut();
    let mut descriptor = null_mut();
    let status = unsafe {
        GetNamedSecurityInfoW(
            wide.as_ptr(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            &mut owner,
            null_mut(),
            &mut acl,
            null_mut(),
            &mut descriptor,
        )
    };
    if status != 0 {
        return Err(io::Error::from_raw_os_error(status as i32).into());
    }
    let _descriptor = SecurityDescriptor(descriptor);
    let user = current_user()?;
    let sid = unsafe { (*user.as_ptr().cast::<TOKEN_USER>()).User.Sid };
    if owner.is_null() || unsafe { EqualSid(owner, sid) } == 0 {
        return Ok(false);
    }
    if !require_private {
        return Ok(true);
    }
    if acl.is_null() {
        return Ok(false);
    } // a null DACL gives everyone full access
    let mut sys = well_known(WinLocalSystemSid)?;
    let mut admins = well_known(WinBuiltinAdministratorsSid)?;
    for index in 0..unsafe { (*acl).AceCount } as u32 {
        let mut ptr = null_mut();
        unsafe {
            checked(GetAce(acl, index, &mut ptr))?;
        }
        if ptr.is_null() {
            return Ok(false);
        }
        let header = unsafe { &*ptr.cast::<ACE_HEADER>() };
        if header.AceFlags & 8 != 0 || header.AceType == 1 {
            continue;
        } // inherit-only or deny
        if header.AceType != 0 || usize::from(header.AceSize) < size_of::<ACCESS_ALLOWED_ACE>() {
            return Ok(false); // unusual allow ACE; cannot prove it is private
        }
        let allowed = unsafe { &mut (*ptr.cast::<ACCESS_ALLOWED_ACE>()).SidStart as *mut u32 };
        if unsafe {
            EqualSid(allowed.cast(), sid)
                | EqualSid(allowed.cast(), sys.as_mut_ptr().cast())
                | EqualSid(allowed.cast(), admins.as_mut_ptr().cast())
        } == 0
        {
            return Ok(false);
        }
    }
    Ok(true)
}

pub(crate) fn private(path: &Path) -> Result<()> {
    ensure!(
        check_owner(path, true)?,
        "FreeHand needs a private Windows path owned by this user (only this user, SYSTEM, and Administrators allowed)"
    );
    Ok(())
}

pub(crate) fn private_dir(path: &Path) -> Result<()> {
    if path.exists() {
        ensure!(fs::symlink_metadata(path)?.is_dir(), "Not a directory");
    } else {
        fs::create_dir_all(path)?;
    }
    private(path)
}

pub(crate) trait OpenMode {
    fn mode(&mut self, mode: u32) -> &mut Self;
}
impl OpenMode for fs::OpenOptions {
    fn mode(&mut self, _mode: u32) -> &mut Self {
        self
    } // inherited Windows DACL, validated at private paths
}

pub(crate) fn stamp(format: &CStr, utc: bool) -> String {
    let mut t = SYSTEMTIME::default();
    unsafe {
        if utc {
            GetSystemTime(&mut t)
        } else {
            GetLocalTime(&mut t)
        }
    }
    let (y, mo, d, h, m, s) = (t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond);
    match format.to_bytes() {
        b"%Y%m%d-%H%M%S" => format!("{y:04}{mo:02}{d:02}-{h:02}{m:02}{s:02}"),
        b"%Y-%m-%d" => format!("{y:04}-{mo:02}-{d:02}"),
        b"%Y-%m-%d %H:%M:%S" => format!("{y:04}-{mo:02}-{d:02} {h:02}:{m:02}:{s:02}"),
        b"%Y-%m-%dT%H:%M:%SZ" => format!("{y:04}-{mo:02}-{d:02}T{h:02}:{m:02}:{s:02}Z"),
        b"%Y-%m-%dT%H:%M:%S%z" => {
            let mut zone = TIME_ZONE_INFORMATION::default();
            let kind = unsafe { GetTimeZoneInformation(&mut zone) };
            let off = -(zone.Bias
                + match kind {
                    1 => zone.StandardBias,
                    2 => zone.DaylightBias,
                    _ => 0,
                });
            let sign = if off < 0 { '-' } else { '+' };
            let (hh, mm) = (off.abs() / 60, off.abs() % 60);
            format!("{y:04}-{mo:02}-{d:02}T{h:02}:{m:02}:{s:02}{sign}{hh:02}{mm:02}")
        }
        _ => unreachable!("unexpected native date format"),
    }
}

pub(crate) fn hidden_input(stdin: &io::Stdin) -> Result<String> {
    let handle = stdin.as_raw_handle();
    let mut old = 0;
    unsafe {
        checked(GetConsoleMode(handle, &mut old))?;
        checked(SetConsoleMode(handle, old & !ENABLE_ECHO_INPUT))
            .context("Cannot disable terminal echo; pipe the key instead")?;
    }
    struct Echo(RawHandle, u32);
    impl Drop for Echo {
        fn drop(&mut self) {
            unsafe {
                SetConsoleMode(self.0, self.1);
            }
        }
    }
    let _echo = Echo(handle, old);
    let mut line = String::new();
    stdin.read_line(&mut line)?;
    eprintln!();
    Ok(line.trim().to_owned())
}

// Do not choose Windows' bash.exe WSL launcher from PATH. The tool promises
// Git-for-Windows bash semantics within the selected native Windows workdir.
pub(crate) fn bash() -> Result<Command> {
    if let Some(value) = std::env::var_os("FREEHAND_BASH") {
        let path = PathBuf::from(value);
        ensure!(
            path.is_absolute()
                && path.is_file()
                && path
                    .file_name()
                    .is_some_and(|s| s.eq_ignore_ascii_case("bash.exe"))
                && path
                    .parent()
                    .and_then(Path::file_name)
                    .is_some_and(|s| s.eq_ignore_ascii_case("bin")),
            "FREEHAND_BASH must be an absolute path to Git for Windows bin/bash.exe"
        );
        return Ok(Command::new(path));
    }
    for (var, subdir) in [
        ("ProgramFiles", "Git"),
        ("ProgramFiles(x86)", "Git"),
        ("LOCALAPPDATA", "Programs/Git"),
    ] {
        if let Some(base) = std::env::var_os(var) {
            let path = PathBuf::from(base).join(subdir).join("bin/bash.exe");
            if path.is_file() {
                return Ok(Command::new(path));
            }
        }
    }
    bail!(
        "This tool needs Git Bash (Git for Windows). Set FREEHAND_BASH to its absolute bin/bash.exe path."
    );
}

pub(crate) struct ProcessGroup(Option<OwnedHandle>);
impl ProcessGroup {
    pub(crate) fn new() -> Result<Self> {
        let raw = unsafe { CreateJobObjectW(null(), null()) };
        if raw.is_null() {
            return Err(io::Error::last_os_error().into());
        }
        Ok(Self(Some(unsafe { OwnedHandle::from_raw_handle(raw) })))
    }
    pub(crate) fn attach_and_start(&self, child: &tokio::process::Child) -> Result<()> {
        let handle = child
            .raw_handle()
            .context("Cannot identify Windows tool process")?;
        let pid = child.id().context("Cannot identify Windows tool process")?;
        let job = self.0.as_ref().expect("new Job object");
        unsafe { checked(AssignProcessToJobObject(job.as_raw_handle(), handle)) }
            .context("Cannot contain the tool in a Windows Job object")?;
        // Command::spawn doesn't expose its primary thread on stable Rust.
        // The freshly created suspended process has exactly one thread.
        let raw = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
        if raw == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error()).context("Cannot locate suspended tool thread");
        }
        let snapshot = unsafe { OwnedHandle::from_raw_handle(raw) };
        let mut entry = THREADENTRY32 {
            dwSize: size_of::<THREADENTRY32>() as u32,
            ..Default::default()
        };
        let mut result = unsafe { Thread32First(snapshot.as_raw_handle(), &mut entry) };
        let mut thread_id = None;
        while result != 0 {
            if entry.th32OwnerProcessID == pid {
                ensure!(thread_id.is_none(), "Ambiguous Windows tool thread");
                thread_id = Some(entry.th32ThreadID);
            }
            entry.dwSize = size_of::<THREADENTRY32>() as u32;
            result = unsafe { Thread32Next(snapshot.as_raw_handle(), &mut entry) };
        }
        let tid = thread_id.context("Cannot locate suspended tool thread")?;
        let raw = unsafe {
            OpenThread(
                THREAD_SUSPEND_RESUME | THREAD_QUERY_LIMITED_INFORMATION,
                0,
                tid,
            )
        };
        if raw.is_null() {
            return Err(io::Error::last_os_error()).context("Cannot open suspended tool thread");
        }
        let thread = unsafe { OwnedHandle::from_raw_handle(raw) };
        ensure!(
            unsafe { GetProcessIdOfThread(thread.as_raw_handle()) } == pid
                && unsafe { ResumeThread(thread.as_raw_handle()) } == 1,
            "Cannot start the contained Windows tool"
        );
        Ok(())
    }
    pub(crate) fn kill(&mut self) {
        if let Some(job) = self.0.take() {
            unsafe {
                TerminateJobObject(job.as_raw_handle(), 1);
            }
        }
    }
    pub(crate) fn disarm(&mut self) {
        self.0 = None;
    }
}
impl Drop for ProcessGroup {
    fn drop(&mut self) {
        self.kill();
    }
}

pub(crate) fn pipe_available(pipe: &io::PipeReader) -> io::Result<Option<usize>> {
    let mut available = 0;
    let result = unsafe {
        checked(PeekNamedPipe(
            pipe.as_raw_handle(),
            null_mut(),
            0,
            null_mut(),
            &mut available,
            null_mut(),
        ))
    };
    match result {
        Ok(()) => Ok(Some(available as usize)),
        Err(err)
            if matches!(
                err.raw_os_error().map(|n| n as u32),
                Some(ERROR_BROKEN_PIPE | ERROR_NO_DATA)
            ) =>
        {
            Ok(None)
        }
        Err(err) => Err(err),
    }
}

fn identity(file: &fs::File) -> io::Result<(u32, u32, u32)> {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    unsafe {
        checked(GetFileInformationByHandle(file.as_raw_handle(), &mut info))?;
    }
    Ok((
        info.dwVolumeSerialNumber,
        info.nFileIndexHigh,
        info.nFileIndexLow,
    ))
}

pub(crate) fn replace_existing(path: &Path, staged: &Path, expected: &fs::File) -> Result<()> {
    let current = fs::OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    ensure!(
        ordinary(&current.metadata()?) && identity(&current)? == identity(expected)?,
        "File changed before writing; no changes made. Read it again before retrying"
    );
    let path: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    let staged: Vec<u16> = staged.as_os_str().encode_wide().chain([0]).collect();
    // Unlike a blind rename, preserve the destination's DACL and attributes.
    unsafe {
        checked(ReplaceFileW(
            path.as_ptr(),
            staged.as_ptr(),
            null(),
            0,
            null(),
            null(),
        ))?;
    }
    Ok(())
}
