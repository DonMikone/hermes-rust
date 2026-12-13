//! Windows pseudo-console (ConPTY) for `terminal(background=true, pty=true)`: upstream spawns these
//! through pywinpty (`process_registry._spawn_local_pty`), 120×30 like its `dimensions=(30, 120)`.

use std::ffi::c_void;
use std::fs::File;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Console::{COORD, ClosePseudoConsole, CreatePseudoConsole, HPCON};
use windows_sys::Win32::System::Pipes::CreatePipe;
use windows_sys::Win32::System::Threading::{
    CREATE_UNICODE_ENVIRONMENT, CreateProcessW, DeleteProcThreadAttributeList,
    EXTENDED_STARTUPINFO_PRESENT, GetExitCodeProcess, INFINITE, InitializeProcThreadAttributeList,
    PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE, PROCESS_INFORMATION, STARTF_USESTDHANDLES, STARTUPINFOEXW,
    TerminateProcess, UpdateProcThreadAttribute, WaitForSingleObject,
};

/// A process attached to a pseudo-console.
pub struct PtyChild {
    process: OwnedHandle,
}

impl PtyChild {
    /// Block until the process exits; its exit code.
    pub fn wait(&mut self) -> Option<i32> {
        let mut code = 0u32;
        // SAFETY: a live process handle and a writable exit-code slot.
        let ok = unsafe {
            WaitForSingleObject(self.process.as_raw_handle(), INFINITE);
            GetExitCodeProcess(self.process.as_raw_handle(), &mut code)
        };
        (ok != 0).then_some(code as i32)
    }

    pub fn kill(&mut self) {
        // SAFETY: a live process handle.
        unsafe { TerminateProcess(self.process.as_raw_handle(), 1) };
    }
}

/// A spawned PTY session: the child, the console's input (keyboard) and output (screen) pipes.
pub struct Pty {
    pub child: PtyChild,
    pub pid: u32,
    pub input: File,
    pub output: File,
}

struct Console(HPCON);

// SAFETY: a pseudo-console handle may be closed from any thread.
unsafe impl Send for Console {}

impl Drop for Console {
    fn drop(&mut self) {
        // SAFETY: the handle came from CreatePseudoConsole and is closed once.
        unsafe { ClosePseudoConsole(self.0) };
    }
}

fn last_error() -> io::Error {
    io::Error::last_os_error()
}

fn pipe() -> io::Result<(OwnedHandle, OwnedHandle)> {
    let (mut r, mut w): (HANDLE, HANDLE) = (null_mut(), null_mut());
    // SAFETY: writable handle slots; the handles are owned right after.
    unsafe {
        if CreatePipe(&mut r, &mut w, null(), 0) == 0 {
            return Err(last_error());
        }
        Ok((
            OwnedHandle::from_raw_handle(r),
            OwnedHandle::from_raw_handle(w),
        ))
    }
}

fn wide(s: &std::ffi::OsStr) -> Vec<u16> {
    s.encode_wide().chain(std::iter::once(0)).collect()
}

/// `program` found on the child's `PATH` (a bare name like `bash` → `…\bash.exe`).
fn find_program(program: &str, env: &[(String, String)]) -> io::Result<PathBuf> {
    let path = env
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("PATH"))
        .map(|(_, v)| v.as_str())
        .unwrap_or("");
    std::env::split_paths(path)
        .map(|d| d.join(format!("{program}.exe")))
        .find(|p| p.is_file())
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "program not found"))
}

/// Append `arg` quoted for `CommandLineToArgvW` / the MSVC runtime.
fn push_arg(out: &mut String, arg: &str) {
    if !arg.is_empty() && !arg.contains([' ', '\t', '\n', '\x0b', '"']) {
        out.push_str(arg);
        return;
    }
    out.push('"');
    let mut backslashes = 0usize;
    for c in arg.chars() {
        if c == '\\' {
            backslashes += 1;
            continue;
        }
        let n = if c == '"' {
            backslashes * 2 + 1
        } else {
            backslashes
        };
        out.extend(std::iter::repeat_n('\\', n));
        backslashes = 0;
        out.push(c);
    }
    out.extend(std::iter::repeat_n('\\', backslashes * 2));
    out.push('"');
}

/// Spawn `argv` (argv[0] resolved on the child's `PATH`) in a new pseudo-console with exactly `env`.
pub fn spawn(argv: &[&str], env: &[(String, String)], cwd: Option<&Path>) -> io::Result<Pty> {
    let program = find_program(argv[0], env)?;
    let mut cmdline = String::new();
    push_arg(&mut cmdline, &program.to_string_lossy());
    for a in &argv[1..] {
        cmdline.push(' ');
        push_arg(&mut cmdline, a);
    }
    let mut cmdline: Vec<u16> = wide(cmdline.as_ref());
    let mut vars: Vec<&(String, String)> = env.iter().collect();
    vars.sort_by_key(|(k, _)| k.to_uppercase());
    let mut block: Vec<u16> = Vec::new();
    for (k, v) in vars {
        block.extend(std::ffi::OsStr::new(&format!("{k}={v}")).encode_wide());
        block.push(0);
    }
    block.extend([0, 0]);
    let cwd = cwd.map(|c| wide(c.as_os_str()));

    let (in_read, in_write) = pipe()?;
    let (out_read, out_write) = pipe()?;
    // SAFETY: a console handle is plain data; CreatePseudoConsole fills it.
    let mut hpc: HPCON = unsafe { std::mem::zeroed() };
    // SAFETY: valid pipe ends and a writable console slot.
    let hr = unsafe {
        CreatePseudoConsole(
            COORD { X: 120, Y: 30 },
            in_read.as_raw_handle(),
            out_write.as_raw_handle(),
            0,
            &mut hpc,
        )
    };
    if hr < 0 {
        return Err(io::Error::from_raw_os_error(hr));
    }
    let console = Console(hpc);

    let mut size = 0usize;
    // SAFETY: the first call only reports the attribute list size.
    unsafe { InitializeProcThreadAttributeList(null_mut(), 1, 0, &mut size) };
    let mut list_buf = vec![0u64; size.div_ceil(8)];
    let list = list_buf.as_mut_ptr().cast::<c_void>();
    // SAFETY: `list` points at `size` writable, 8-aligned bytes kept alive until deleted below.
    unsafe {
        if InitializeProcThreadAttributeList(list, 1, 0, &mut size) == 0 {
            return Err(last_error());
        }
        if UpdateProcThreadAttribute(
            list,
            0,
            PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE as usize,
            console.0 as *const c_void,
            size_of::<HPCON>(),
            null_mut(),
            null(),
        ) == 0
        {
            let e = last_error();
            DeleteProcThreadAttributeList(list);
            return Err(e);
        }
    }
    // SAFETY: STARTUPINFOEXW and PROCESS_INFORMATION are plain data; zero is their initial state.
    let mut si: STARTUPINFOEXW = unsafe { std::mem::zeroed() };
    si.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
    // Without this a child of a process with redirected stdio would inherit those, not the console.
    si.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    si.StartupInfo.hStdInput = INVALID_HANDLE_VALUE;
    si.StartupInfo.hStdOutput = INVALID_HANDLE_VALUE;
    si.StartupInfo.hStdError = INVALID_HANDLE_VALUE;
    si.lpAttributeList = list;
    let mut pi: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: NUL-terminated wide strings and blocks, all alive for the call.
    let ok = unsafe {
        let ok = CreateProcessW(
            null(),
            cmdline.as_mut_ptr(),
            null(),
            null(),
            0,
            EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT,
            block.as_ptr().cast(),
            cwd.as_ref().map_or(null(), |c| c.as_ptr()),
            &si.StartupInfo,
            &mut pi,
        );
        DeleteProcThreadAttributeList(list);
        ok
    };
    if ok == 0 {
        return Err(last_error());
    }
    // SAFETY: CreateProcessW returned owned process and thread handles.
    let process = unsafe {
        drop(OwnedHandle::from_raw_handle(pi.hThread));
        OwnedHandle::from_raw_handle(pi.hProcess)
    };
    // The console keeps its own pipe ends; ours would hold the output open past the child's exit.
    drop((in_read, out_write));
    // The output pipe reports end-of-file only once the console closes: close it at exit.
    let waiter = process.try_clone()?;
    std::thread::spawn(move || {
        // SAFETY: a live (duplicated) process handle.
        unsafe { WaitForSingleObject(waiter.as_raw_handle(), INFINITE) };
        drop(console);
    });
    Ok(Pty {
        child: PtyChild { process },
        pid: pi.dwProcessId,
        input: File::from(in_write),
        output: File::from(out_read),
    })
}
