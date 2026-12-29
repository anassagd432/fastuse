//! Local connection between the MCP server and the native host the browser starts:
//! a named pipe on Windows (only this user and SYSTEM may open it), a Unix socket inside a private
//! folder elsewhere. Both are byte streams used as strict request / response lines, so a stream
//! is never read and written at the same time (that would deadlock a synchronous Windows pipe).

use std::io;

#[cfg(unix)]
pub use unix::{connect, Listener, Stream};
#[cfg(windows)]
pub use win::{connect, Listener, Stream};

/// Where the host of process `pid` listens.
pub fn endpoint_name(pid: u32) -> String {
    #[cfg(windows)]
    {
        let user = std::env::var("USERNAME").unwrap_or_default();
        format!(
            r"\\.\pipe\fastuse-browser-{}-{pid}",
            user.replace(['\\', '/', ' '], "_")
        )
    }
    #[cfg(unix)]
    {
        super::data_dir()
            .join("sock")
            .join(format!("{pid}.sock"))
            .display()
            .to_string()
    }
}

#[allow(dead_code)]
fn unsupported() -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, "no local IPC on this platform")
}

#[cfg(windows)]
mod win {
    use std::collections::VecDeque;
    use std::fs::{File, OpenOptions};
    use std::io;
    use std::os::windows::io::{FromRawHandle, RawHandle};
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    use windows::core::{PCWSTR, PWSTR};
    use windows::Win32::Foundation::{
        CloseHandle, GetLastError, LocalFree, ERROR_PIPE_CONNECTED, HANDLE, HLOCAL,
    };
    use windows::Win32::Security::Authorization::{
        ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
        SDDL_REVISION_1,
    };
    use windows::Win32::Security::{
        GetTokenInformation, TokenUser, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_QUERY,
        TOKEN_USER,
    };
    use windows::Win32::Storage::FileSystem::PIPE_ACCESS_DUPLEX;
    use windows::Win32::System::Pipes::{
        ConnectNamedPipe, CreateNamedPipeW, WaitNamedPipeW, PIPE_READMODE_BYTE,
        PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
    };
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    pub type Stream = File;

    const PREWARMED_PIPE_INSTANCES: usize = 8;
    const ERROR_PIPE_BUSY_CODE: i32 = 231;

    pub struct Listener {
        name: Vec<u16>,
        sd: isize,
        /// Pre-warmed pool of ready pipe instances so 8+ parallel workers never hit `ERROR_PIPE_BUSY`.
        pending: Mutex<VecDeque<isize>>,
    }

    unsafe fn make_instance(name: &[u16], sd: isize) -> io::Result<isize> {
        let sa = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd as *mut std::ffi::c_void,
            bInheritHandle: false.into(),
        };
        let h = CreateNamedPipeW(
            PCWSTR(name.as_ptr()),
            PIPE_ACCESS_DUPLEX,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            PIPE_UNLIMITED_INSTANCES,
            1 << 16,
            1 << 16,
            0,
            Some(&sa),
        );
        if h.is_invalid() {
            return Err(io::Error::last_os_error());
        }
        Ok(h.0 as isize)
    }

    fn current_user_sid() -> Option<String> {
        unsafe {
            let mut tok = HANDLE::default();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut tok).is_err() {
                return None;
            }
            let mut needed = 0u32;
            let _ = GetTokenInformation(tok, TokenUser, None, 0, &mut needed);
            if needed == 0 {
                let _ = CloseHandle(tok);
                return None;
            }
            let mut buf = vec![0u8; needed as usize];
            let ok = GetTokenInformation(
                tok,
                TokenUser,
                Some(buf.as_mut_ptr() as *mut _),
                needed,
                &mut needed,
            )
            .is_ok();
            let _ = CloseHandle(tok);
            if !ok {
                return None;
            }
            let tu = &*(buf.as_ptr() as *const TOKEN_USER);
            let mut sid_w = PWSTR::null();
            if ConvertSidToStringSidW(tu.User.Sid, &mut sid_w).is_err() || sid_w.is_null() {
                return None;
            }
            let s = sid_w.to_string().ok();
            let _ = LocalFree(Some(HLOCAL(sid_w.0 as *mut std::ffi::c_void)));
            s
        }
    }

    impl Listener {
        pub fn bind(name: &str) -> io::Result<Listener> {
            let name: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
            let mut psd = PSECURITY_DESCRIPTOR::default();
            // Full access for owner, explicit user SID (covers UAC/sandbox elevation mismatch), and SYSTEM
            let sddl = match current_user_sid() {
                Some(sid) => format!("D:P(A;;GA;;;OW)(A;;GA;;;{sid})(A;;GA;;;SY)"),
                None => "D:P(A;;GA;;;OW)(A;;GA;;;SY)".to_string(),
            };
            let sddl_w: Vec<u16> = sddl.encode_utf16().chain(Some(0)).collect();
            unsafe {
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    PCWSTR(sddl_w.as_ptr()),
                    SDDL_REVISION_1,
                    &mut psd,
                    None,
                )
                .map_err(|e| io::Error::other(e.to_string()))?;
            }
            let sd = psd.0 as isize;
            let mut pool = VecDeque::with_capacity(PREWARMED_PIPE_INSTANCES);
            for _ in 0..PREWARMED_PIPE_INSTANCES {
                pool.push_back(unsafe { make_instance(&name, sd)? });
            }
            Ok(Listener {
                name,
                sd,
                pending: Mutex::new(pool),
            })
        }

        pub fn accept(&self) -> io::Result<Stream> {
            let h = {
                let mut g = self.pending.lock().unwrap();
                let popped = match g.pop_front() {
                    Some(existing) => existing,
                    None => unsafe { make_instance(&self.name, self.sd)? },
                };
                // Immediately replenish before blocking in ConnectNamedPipe so concurrent workers
                // always find pre-created pipe instances waiting in the kernel.
                while g.len() < PREWARMED_PIPE_INSTANCES {
                    if let Ok(fresh) = unsafe { make_instance(&self.name, self.sd) } {
                        g.push_back(fresh);
                    } else {
                        break;
                    }
                }
                popped
            };
            unsafe {
                let handle = HANDLE(h as *mut std::ffi::c_void);
                if ConnectNamedPipe(handle, None).is_err() && GetLastError() != ERROR_PIPE_CONNECTED
                {
                    let err = io::Error::last_os_error();
                    let _ = CloseHandle(handle);
                    return Err(err);
                }
                Ok(File::from_raw_handle(h as RawHandle))
            }
        }
    }

    impl Drop for Listener {
        fn drop(&mut self) {
            unsafe {
                if let Ok(mut g) = self.pending.lock() {
                    while let Some(h) = g.pop_front() {
                        let _ = CloseHandle(HANDLE(h as *mut std::ffi::c_void));
                    }
                }
                let _ = LocalFree(Some(HLOCAL(self.sd as *mut std::ffi::c_void)));
            }
        }
    }

    pub fn connect(name: &str) -> io::Result<Stream> {
        let deadline = Instant::now() + Duration::from_millis(600);
        let name_w: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
        loop {
            match OpenOptions::new().read(true).write(true).open(name) {
                Ok(f) => return Ok(f),
                Err(e)
                    if e.raw_os_error() == Some(ERROR_PIPE_BUSY_CODE)
                        && Instant::now() < deadline =>
                {
                    unsafe {
                        let _ = WaitNamedPipeW(PCWSTR(name_w.as_ptr()), 25);
                    }
                    std::thread::sleep(Duration::from_millis(2));
                }
                Err(e) => return Err(e),
            }
        }
    }
}

#[cfg(unix)]
mod unix {
    use std::io;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::Path;

    pub type Stream = UnixStream;

    pub struct Listener(UnixListener, String);

    impl Listener {
        pub fn bind(name: &str) -> io::Result<Listener> {
            let p = Path::new(name);
            if let Some(dir) = p.parent() {
                std::fs::create_dir_all(dir)?;
                std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
            }
            let _ = std::fs::remove_file(p);
            let l = UnixListener::bind(p)?;
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o600))?;
            Ok(Listener(l, name.to_string()))
        }

        pub fn accept(&self) -> io::Result<Stream> {
            self.0.accept().map(|(s, _)| s)
        }
    }

    impl Drop for Listener {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.1);
        }
    }

    pub fn connect(name: &str) -> io::Result<Stream> {
        UnixStream::connect(name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::sync::{Arc, Barrier};

    #[test]
    fn concurrent_clients_connect_without_pipe_busy_race() {
        let ep = format!(
            "{}-test-{}",
            endpoint_name(std::process::id()),
            crate::fsutil::random_hex(4).unwrap()
        );
        let listener = Arc::new(Listener::bind(&ep).expect("bind ipc listener"));
        let clients = 12usize;
        let l_srv = listener.clone();
        let srv_thread = std::thread::spawn(move || {
            for _ in 0..clients {
                let mut stream = l_srv.accept().expect("accept client");
                std::thread::spawn(move || {
                    let mut line = String::new();
                    let mut rd = BufReader::new(&stream);
                    rd.read_line(&mut line).expect("read req");
                    stream
                        .write_all(format!("ack:{line}").as_bytes())
                        .expect("write ack");
                });
            }
        });

        let barrier = Arc::new(Barrier::new(clients));
        let mut handles = Vec::with_capacity(clients);
        for idx in 0..clients {
            let b = barrier.clone();
            let ep_c = ep.clone();
            handles.push(std::thread::spawn(move || {
                b.wait();
                let mut s = connect(&ep_c).expect("concurrent ipc connect must succeed");
                s.write_all(format!("worker-{idx}\n").as_bytes())
                    .expect("client write");
                let mut reply = String::new();
                BufReader::new(&s)
                    .read_line(&mut reply)
                    .expect("client read");
                assert_eq!(reply.trim(), format!("ack:worker-{idx}"));
            }));
        }
        for h in handles {
            h.join().expect("client thread panicked");
        }
        srv_thread.join().expect("server thread panicked");
    }
}
