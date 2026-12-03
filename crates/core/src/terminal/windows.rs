//! Windows ConPTY。試験は必須にしない。プロセスは Drop / close で止める。

#![cfg(windows)]

use std::fs::File;
use std::io::{Read, Write};
use std::os::windows::io::{AsRawHandle, FromRawHandle, RawHandle};
use std::path::Path;
use std::ptr;
use std::mem::size_of;

use windows_sys::Win32::Foundation::{
    CloseHandle, HANDLE, INVALID_HANDLE_VALUE, TRUE, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::System::Console::{
    ClosePseudoConsole, COORD, CreatePseudoConsole, HPCON, ResizePseudoConsole,
};
use windows_sys::Win32::System::Pipes::{CreatePipe, PeekNamedPipe};
use windows_sys::Win32::System::Threading::{
    CREATE_UNICODE_ENVIRONMENT, CreateProcessW, DeleteProcThreadAttributeList,
    EXTENDED_STARTUPINFO_PRESENT, GetExitCodeProcess, InitializeProcThreadAttributeList, PROCESS_INFORMATION,
    STARTUPINFOEXW, UpdateProcThreadAttribute, WaitForSingleObject,
};
use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;

use crate::agent::location::LaunchSpec;
use super::ShellIo;
use super::shells::ShellChoice;
use super::shells::windows_launch_spec;

const PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE: usize = 0x00020016;
const STARTF_USESTDHANDLES: u32 = 0x00000100;

pub struct WinPty {
    input: File,
    output: Option<File>,
    process: HANDLE,
    thread: HANDLE,
    pc: HPCON,
    closed: bool,
}

unsafe impl Send for WinPty {}

impl WinPty {
    pub fn spawn(choice: &ShellChoice, cwd: Option<&Path>, env: &[(String, String)]) -> Result<Self, String> {
        let mut launch = windows_launch_spec(choice, cwd)?;
        launch.env.extend_from_slice(env);
        Self::spawn_launch(&launch, &[], true)
    }

    pub(super) fn spawn_launch(launch: &LaunchSpec, remove_env: &[&str], shell: bool) -> Result<Self, String> {
        let environment = crate::agent::windows_job::environment(&launch.env, remove_env)
            .map_err(|err| err.to_string())?;
        let mut sa = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: ptr::null_mut(),
            bInheritHandle: TRUE,
        };
        let mut input_read = INVALID_HANDLE_VALUE;
        let mut input_write = INVALID_HANDLE_VALUE;
        let mut output_read = INVALID_HANDLE_VALUE;
        let mut output_write = INVALID_HANDLE_VALUE;
        if unsafe { CreatePipe(&mut input_read, &mut input_write, &mut sa, 0) } == 0 {
            return Err("pipe を作れません".into());
        }
        if unsafe { CreatePipe(&mut output_read, &mut output_write, &mut sa, 0) } == 0 {
            unsafe {
                CloseHandle(input_read);
                CloseHandle(input_write);
            }
            return Err("pipe を作れません".into());
        }
        let size = COORD { X: 80, Y: 24 };
        let mut pc: HPCON = 0 as HPCON;
        let hr = unsafe { CreatePseudoConsole(size, input_read, output_write, 0, &mut pc) };
        // 子に渡す端はコンソール側が持つので、親では閉じる。
        unsafe {
            CloseHandle(input_read);
            CloseHandle(output_write);
        }
        if hr != 0 {
            unsafe {
                CloseHandle(input_write);
                CloseHandle(output_read);
            }
            return Err("ConPTY を作れません".into());
        }

        let mut attr_size = 0usize;
        unsafe {
            InitializeProcThreadAttributeList(ptr::null_mut(), 1, 0, &mut attr_size);
        }
        let mut attr_buf = vec![0u8; attr_size];
        let attr_list = attr_buf.as_mut_ptr() as *mut _;
        if unsafe { InitializeProcThreadAttributeList(attr_list, 1, 0, &mut attr_size) } == 0 {
            unsafe {
                CloseHandle(input_write);
                CloseHandle(output_read);
                ClosePseudoConsole(pc);
            }
            return Err("ConPTY を設定できません".into());
        }
        if unsafe {
            UpdateProcThreadAttribute(
                attr_list,
                0,
                PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE,
                pc as *mut _,
                size_of::<HPCON>(),
                ptr::null_mut(),
                ptr::null_mut(),
            )
        } == 0
        {
            unsafe {
                DeleteProcThreadAttributeList(attr_list);
                CloseHandle(input_write);
                CloseHandle(output_read);
                ClosePseudoConsole(pc);
            }
            return Err("ConPTY を設定できません".into());
        }

        let mut cmdline = wide(&join_args(&launch.program, &launch.args));
        let mut cwd_wide = launch.cwd.as_ref().map(|p| wide(&p.to_string_lossy()));
        let mut si: STARTUPINFOEXW = unsafe { std::mem::zeroed() };
        si.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
        si.StartupInfo.dwFlags |= STARTF_USESTDHANDLES;
        si.lpAttributeList = attr_list;
        let mut pi: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
        let ok = unsafe {
            CreateProcessW(
                ptr::null(),
                cmdline.as_mut_ptr(),
                ptr::null_mut(),
                ptr::null_mut(),
                0,
                // The pseudoconsole attribute attaches the child to our windowless console.
                EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT,
                environment.as_ref().map_or(ptr::null(), |block| block.as_ptr().cast()),
                cwd_wide
                    .as_mut()
                    .map(|s| s.as_mut_ptr())
                    .unwrap_or(ptr::null_mut()),
                &mut si.StartupInfo,
                &mut pi,
            )
        };
        let failure = (ok == 0).then(std::io::Error::last_os_error);
        unsafe { DeleteProcThreadAttributeList(attr_list) };
        if let Some(error) = failure {
            unsafe {
                CloseHandle(input_write);
                CloseHandle(output_read);
                ClosePseudoConsole(pc);
            }
            return Err(super::spawn_failure(&error, &launch.program, launch.cwd.as_deref(), shell));
        }
        let input = unsafe { File::from_raw_handle(input_write as RawHandle) };
        let output = unsafe { File::from_raw_handle(output_read as RawHandle) };
        Ok(Self {
            input,
            output: Some(output),
            process: pi.hProcess,
            thread: pi.hThread,
            pc,
            closed: false,
        })
    }
}

impl ShellIo for WinPty {
    fn resize(&mut self, cols: u16, rows: u16) -> Result<(), String> {
        let hr = unsafe { ResizePseudoConsole(self.pc, COORD { X: cols as i16, Y: rows as i16 }) };
        if hr == 0 { Ok(()) } else { Err(format!("ConPTY のサイズを変えられません: {hr:#x}")) }
    }

    fn write(&mut self, bytes: &[u8]) -> Result<(), String> {
        if self.closed {
            return Err("closed".into());
        }
        self.input.write_all(bytes).map_err(|err| err.to_string())
    }

    fn read(&mut self) -> Result<Vec<u8>, String> {
        if self.closed {
            return Err("closed".into());
        }
        let Some(output) = &mut self.output else {
            return Ok(Vec::new());
        };
        let handle = output.as_raw_handle() as HANDLE;
        let mut avail: u32 = 0;
        let peeked = unsafe {
            PeekNamedPipe(
                handle,
                ptr::null_mut(),
                0,
                ptr::null_mut(),
                &mut avail,
                ptr::null_mut(),
            )
        };
        if peeked == 0 || avail == 0 {
            return Ok(Vec::new());
        }
        let mut buf = vec![0u8; avail as usize];
        match output.read(&mut buf) {
            Ok(0) => Ok(Vec::new()),
            Ok(n) => {
                buf.truncate(n);
                Ok(buf)
            }
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => Ok(Vec::new()),
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => Ok(Vec::new()),
            Err(err) => Err(err.to_string()),
        }
    }

    fn exit_code(&mut self) -> Result<Option<i32>, String> {
        match unsafe { WaitForSingleObject(self.process, 0) } {
            WAIT_TIMEOUT => Ok(None),
            WAIT_OBJECT_0 => {
                let mut code = 0;
                if unsafe { GetExitCodeProcess(self.process, &mut code) } == 0 {
                    return Err(std::io::Error::last_os_error().to_string());
                }
                Ok(Some(code as i32))
            }
            _ => Err(std::io::Error::last_os_error().to_string()),
        }
    }

    fn close(&mut self) -> Result<(), String> {
        if self.closed {
            return Ok(());
        }
        self.closed = true;
        // Older Windows versions wait for the output to drain in ClosePseudoConsole.
        drop(self.output.take());
        unsafe {
            if !self.process.is_null() && self.process != INVALID_HANDLE_VALUE {
                let _ = windows_sys::Win32::System::Threading::TerminateProcess(self.process, 1);
                let _ = CloseHandle(self.process);
            }
            if !self.thread.is_null() && self.thread != INVALID_HANDLE_VALUE {
                let _ = CloseHandle(self.thread);
            }
            if self.pc != 0 {
                ClosePseudoConsole(self.pc);
            }
        }
        Ok(())
    }
}

impl Drop for WinPty {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

pub(crate) fn join_args(program: &str, args: &[String]) -> String {
    let mut out = quote(program);
    for arg in args {
        out.push(' ');
        out.push_str(&quote(arg));
    }
    out
}

fn quote(arg: &str) -> String {
    if !arg.is_empty() && !arg.chars().any(|c| c == ' ' || c == '\t' || c == '"') {
        return arg.to_string();
    }
    let mut out = String::from('"');
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        match ch {
            '\\' => backslashes += 1,
            '"' => {
                for _ in 0..(backslashes * 2 + 1) {
                    out.push('\\');
                }
                backslashes = 0;
                out.push('"');
            }
            _ => {
                for _ in 0..backslashes {
                    out.push('\\');
                }
                backslashes = 0;
                out.push(ch);
            }
        }
    }
    for _ in 0..(backslashes * 2) {
        out.push('\\');
    }
    out.push('"');
    out
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

