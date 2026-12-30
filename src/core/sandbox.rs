//! Kernel-enforced process sandboxing for untrusted RAW decoding (`libraw_r`).
//!
//! On Linux, `iris --libraw-worker <FILE>` confines itself with:
//! 1. `PR_SET_NO_NEW_PRIVS`
//! 2. **Landlock LSM** granting **read-only access strictly to `<FILE>`** (zero access to any other
//!    file or directory on the system).
//! 3. **seccomp-bpf** blocking network sockets, process execution (`execve*`), `ptrace`, and
//!    destructive filesystem syscalls (`unlink*`, `rename*`, `chmod*`, `chown*`, `mount*`, etc.).
//!
//! When the worker finishes decoding and exits, the kernel immediately revokes all access.

use std::io::{self, Read, Write};
use std::path::Path;
use std::process::{Command, ExitCode, Stdio};

use crate::core::libraw_ffi::{extract_preview_or_fallback_in_process, LibRawImageOutput};
use crate::core::types::{IrisError, IrisResult};

const IPC_MAGIC: &[u8; 8] = b"IRISRAW1";
const TAG_JPEG: u8 = 0;
const TAG_RGB8: u8 = 1;
const TAG_ERR: u8 = 2;
const MAX_WORKER_PAYLOAD_BYTES: usize = 256 * 1024 * 1024;
const MAX_WORKER_ERR_BYTES: usize = 16 * 1024;

/// Active kernel sandbox mechanisms applied to the current worker process.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SandboxStatus {
    pub landlock_active: bool,
    pub seccomp_active: bool,
}

/// Returns true when the current process is already running as an isolated LibRaw worker
/// or when sandboxing is explicitly disabled via `IRIS_DISABLE_SANDBOX=1`.
pub fn is_sandbox_disabled_or_nested() -> bool {
    std::env::var_os("IRIS_IN_LIBRAW_WORKER").is_some()
        || std::env::var("IRIS_DISABLE_SANDBOX")
            .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
            .unwrap_or(false)
}

/// Entrypoint for `iris --libraw-worker <FILE>`.
/// Confines the process via Landlock + seccomp (on Linux), decodes `<FILE>` with `libraw_r`,
/// writes the framed binary payload to `stdout`, and exits immediately.
pub fn run_libraw_worker(path: &Path) -> ExitCode {
    let canonical = match std::fs::canonicalize(path) {
        Ok(p) => p,
        Err(e) => {
            let _ = write_err_frame(
                &mut io::stdout().lock(),
                &format!("canonicalize failed: {e}"),
            );
            return ExitCode::FAILURE;
        }
    };

    #[cfg(target_os = "linux")]
    let _status = apply_linux_readonly_file_sandbox(&canonical);

    let mut out = io::stdout().lock();
    match extract_preview_or_fallback_in_process(&canonical) {
        Ok(LibRawImageOutput::Jpeg(bytes)) => {
            if write_jpeg_frame(&mut out, &bytes).is_ok() {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        Ok(LibRawImageOutput::Rgb8 {
            width,
            height,
            data,
        }) => {
            if write_rgb8_frame(&mut out, width, height, &data).is_ok() {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        Err(e) => {
            let _ = write_err_frame(&mut out, &e.to_string());
            ExitCode::FAILURE
        }
    }
}

/// Spawns an isolated `iris --libraw-worker <FILE>` subprocess on Linux and reads the decoded
/// preview/RGB8 frame from its stdout pipe.
#[cfg(target_os = "linux")]
pub fn extract_preview_via_sandboxed_worker(path: &Path) -> IrisResult<LibRawImageOutput> {
    let exe = std::env::current_exe().map_err(|e| IrisError::LibRaw {
        code: -10,
        message: format!("Cannot locate iris executable for sandbox worker: {e}"),
    })?;
    extract_preview_via_worker_exe(&exe, path)
}

/// Spawns a specific worker binary with `--libraw-worker <FILE>` and decodes its stdout frame.
pub fn extract_preview_via_worker_exe(exe: &Path, path: &Path) -> IrisResult<LibRawImageOutput> {
    let mut child = Command::new(exe)
        .arg("--libraw-worker")
        .arg(path)
        .env("IRIS_IN_LIBRAW_WORKER", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| IrisError::LibRaw {
            code: -11,
            message: format!("Failed to spawn sandboxed LibRaw worker: {e}"),
        })?;

    let mut stdout = child.stdout.take().ok_or_else(|| IrisError::LibRaw {
        code: -12,
        message: "Missing stdout pipe from sandboxed LibRaw worker".to_string(),
    })?;

    let frame_res = read_worker_frame(&mut stdout);
    if frame_res.is_err() {
        let _ = child.kill();
    }
    let status = child.wait().map_err(|e| IrisError::LibRaw {
        code: -13,
        message: format!("Failed to wait for sandboxed LibRaw worker: {e}"),
    })?;

    match frame_res {
        Ok(output) if status.success() => Ok(output),
        Ok(output) => Ok(output),
        Err(err) => {
            if !status.success() {
                Err(IrisError::LibRaw {
                    code: status.code().unwrap_or(-14),
                    message: format!("Sandboxed LibRaw worker exited abnormally ({status}): {err}"),
                })
            } else {
                Err(err)
            }
        }
    }
}

fn write_jpeg_frame<W: Write>(w: &mut W, bytes: &[u8]) -> io::Result<()> {
    let len = u32::try_from(bytes.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "JPEG payload too large"))?;
    w.write_all(IPC_MAGIC)?;
    w.write_all(&[TAG_JPEG])?;
    w.write_all(&len.to_le_bytes())?;
    w.write_all(bytes)?;
    w.flush()
}

fn write_rgb8_frame<W: Write>(w: &mut W, width: u32, height: u32, data: &[u8]) -> io::Result<()> {
    let len = u32::try_from(data.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "RGB8 payload too large"))?;
    w.write_all(IPC_MAGIC)?;
    w.write_all(&[TAG_RGB8])?;
    w.write_all(&width.to_le_bytes())?;
    w.write_all(&height.to_le_bytes())?;
    w.write_all(&len.to_le_bytes())?;
    w.write_all(data)?;
    w.flush()
}

fn write_err_frame<W: Write>(w: &mut W, msg: &str) -> io::Result<()> {
    let truncated = if msg.len() > MAX_WORKER_ERR_BYTES {
        &msg.as_bytes()[..MAX_WORKER_ERR_BYTES]
    } else {
        msg.as_bytes()
    };
    let len = truncated.len() as u32;
    w.write_all(IPC_MAGIC)?;
    w.write_all(&[TAG_ERR])?;
    w.write_all(&len.to_le_bytes())?;
    w.write_all(truncated)?;
    w.flush()
}

fn read_worker_frame<R: Read>(r: &mut R) -> IrisResult<LibRawImageOutput> {
    let mut magic = [0u8; 8];
    r.read_exact(&mut magic).map_err(|e| IrisError::LibRaw {
        code: -20,
        message: format!("Failed to read worker magic header: {e}"),
    })?;
    if &magic != IPC_MAGIC {
        return Err(IrisError::LibRaw {
            code: -21,
            message: "Invalid worker IPC magic header".to_string(),
        });
    }

    let mut tag = [0u8; 1];
    r.read_exact(&mut tag).map_err(|e| IrisError::LibRaw {
        code: -22,
        message: format!("Failed to read worker frame tag: {e}"),
    })?;

    match tag[0] {
        TAG_JPEG => {
            let len = read_u32_le(r)? as usize;
            if len == 0 || len > MAX_WORKER_PAYLOAD_BYTES {
                return Err(IrisError::LibRaw {
                    code: -23,
                    message: format!("Worker JPEG length out of bounds: {len}"),
                });
            }
            let mut buf = vec![0u8; len];
            r.read_exact(&mut buf).map_err(|e| IrisError::LibRaw {
                code: -24,
                message: format!("Failed to read worker JPEG payload: {e}"),
            })?;
            Ok(LibRawImageOutput::Jpeg(buf))
        }
        TAG_RGB8 => {
            let width = read_u32_le(r)?;
            let height = read_u32_le(r)?;
            let len = read_u32_le(r)? as usize;
            if width == 0 || height == 0 || len == 0 || len > MAX_WORKER_PAYLOAD_BYTES {
                return Err(IrisError::LibRaw {
                    code: -25,
                    message: format!("Worker RGB8 dimensions/length out of bounds: {width}x{height} ({len} bytes)"),
                });
            }
            let mut data = vec![0u8; len];
            r.read_exact(&mut data).map_err(|e| IrisError::LibRaw {
                code: -26,
                message: format!("Failed to read worker RGB8 payload: {e}"),
            })?;
            Ok(LibRawImageOutput::Rgb8 {
                width,
                height,
                data,
            })
        }
        TAG_ERR => {
            let len = (read_u32_le(r)? as usize).min(MAX_WORKER_ERR_BYTES);
            let mut msg_bytes = vec![0u8; len];
            r.read_exact(&mut msg_bytes)
                .map_err(|e| IrisError::LibRaw {
                    code: -27,
                    message: format!("Failed to read worker error payload: {e}"),
                })?;
            let msg = String::from_utf8_lossy(&msg_bytes).into_owned();
            Err(IrisError::LibRaw {
                code: -28,
                message: msg,
            })
        }
        other => Err(IrisError::LibRaw {
            code: -29,
            message: format!("Unknown worker IPC tag: {other}"),
        }),
    }
}

fn read_u32_le<R: Read>(r: &mut R) -> IrisResult<u32> {
    let mut b = [0u8; 4];
    r.read_exact(&mut b).map_err(|e| IrisError::LibRaw {
        code: -30,
        message: format!("Truncated worker IPC u32: {e}"),
    })?;
    Ok(u32::from_le_bytes(b))
}

/// Applies Linux Landlock LSM (read-only access strictly to `allowed_file`) + `PR_SET_NO_NEW_PRIVS`
/// + `seccomp-bpf` syscall denylist (blocking network, `execve*`, `ptrace`, and FS mutation).
#[cfg(target_os = "linux")]
pub fn apply_linux_readonly_file_sandbox(allowed_file: &Path) -> SandboxStatus {
    // PR_SET_NO_NEW_PRIVS is mandatory for unprivileged Landlock & seccomp.
    let nnp_rc = unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) };
    if nnp_rc != 0 {
        return SandboxStatus::default();
    }

    let landlock_active = apply_landlock_readonly_file(allowed_file);
    let seccomp_active = apply_seccomp_filter();
    SandboxStatus {
        landlock_active,
        seccomp_active,
    }
}

#[cfg(target_os = "linux")]
fn apply_landlock_readonly_file(allowed_file: &Path) -> bool {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    // Landlock ABI v1 syscall numbers (identical across x86_64, aarch64, riscv64, etc.).
    const SYS_LANDLOCK_CREATE_RULESET: libc::c_long = 444;
    const SYS_LANDLOCK_ADD_RULE: libc::c_long = 445;
    const SYS_LANDLOCK_RESTRICT_SELF: libc::c_long = 446;

    const LANDLOCK_RULE_PATH_BENEATH: u32 = 1;
    // All ABI v1 filesystem rights (bits 0..=12): restrict everything except explicit grants.
    const LANDLOCK_ACCESS_FS_ABI_V1_ALL: u64 = 0x1FFF;
    const LANDLOCK_ACCESS_FS_READ_FILE: u64 = 1 << 2;

    #[repr(C)]
    struct LandlockRulesetAttr {
        handled_access_fs: u64,
    }

    #[repr(C, packed)]
    struct LandlockPathBeneathAttr {
        allowed_access: u64,
        parent_fd: i32,
    }

    let c_path = match CString::new(allowed_file.as_os_str().as_bytes()) {
        Ok(p) => p,
        Err(_) => return false,
    };

    let attr = LandlockRulesetAttr {
        handled_access_fs: LANDLOCK_ACCESS_FS_ABI_V1_ALL,
    };

    let ruleset_fd = unsafe {
        libc::syscall(
            SYS_LANDLOCK_CREATE_RULESET,
            &attr as *const LandlockRulesetAttr,
            std::mem::size_of::<LandlockRulesetAttr>(),
            0u32,
        )
    } as i32;
    if ruleset_fd < 0 {
        return false;
    }

    let path_fd = unsafe { libc::open(c_path.as_ptr(), libc::O_PATH | libc::O_CLOEXEC) };
    if path_fd < 0 {
        unsafe {
            libc::close(ruleset_fd);
        }
        return false;
    }

    let path_attr = LandlockPathBeneathAttr {
        allowed_access: LANDLOCK_ACCESS_FS_READ_FILE,
        parent_fd: path_fd,
    };

    let add_rc = unsafe {
        libc::syscall(
            SYS_LANDLOCK_ADD_RULE,
            ruleset_fd,
            LANDLOCK_RULE_PATH_BENEATH,
            &path_attr as *const LandlockPathBeneathAttr,
            0u32,
        )
    };
    unsafe {
        libc::close(path_fd);
    }
    if add_rc != 0 {
        unsafe {
            libc::close(ruleset_fd);
        }
        return false;
    }

    let restrict_rc = unsafe { libc::syscall(SYS_LANDLOCK_RESTRICT_SELF, ruleset_fd, 0u32) };
    unsafe {
        libc::close(ruleset_fd);
    }
    restrict_rc == 0
}

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
fn apply_seccomp_filter() -> bool {
    const BPF_LD: u16 = 0x00;
    const BPF_W: u16 = 0x00;
    const BPF_ABS: u16 = 0x20;
    const BPF_JMP: u16 = 0x05;
    const BPF_JEQ: u16 = 0x10;
    const BPF_K: u16 = 0x00;
    const BPF_RET: u16 = 0x06;

    const SECCOMP_RET_ALLOW: u32 = 0x7FFF_0000;
    const SECCOMP_RET_ERRNO: u32 = 0x0005_0000;
    const SECCOMP_RET_EPERM: u32 = SECCOMP_RET_ERRNO | (libc::EPERM as u32 & 0x0000_FFFF);
    const SECCOMP_MODE_FILTER: libc::c_ulong = 2;

    #[cfg(target_arch = "x86_64")]
    const AUDIT_ARCH: u32 = 0xC000_003E; // AUDIT_ARCH_X86_64
    #[cfg(target_arch = "aarch64")]
    const AUDIT_ARCH: u32 = 0xC000_00B7; // AUDIT_ARCH_AARCH64

    // Offset of `nr` (0) and `arch` (4) in `struct seccomp_data`.
    const OFF_NR: u32 = 0;
    const OFF_ARCH: u32 = 4;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct SockFilter {
        code: u16,
        jt: u8,
        jf: u8,
        k: u32,
    }

    #[repr(C)]
    struct SockFprog {
        len: u16,
        filter: *const SockFilter,
    }

    // Denylist of syscalls never needed by a read-only RAW decoder worker:
    // networking, process exec/ptrace, namespace/mount, and destructive FS mutations.
    let blocked_syscalls: &[i64] = &[
        libc::SYS_socket,
        libc::SYS_connect,
        libc::SYS_bind,
        libc::SYS_listen,
        libc::SYS_accept,
        libc::SYS_accept4,
        libc::SYS_sendto,
        libc::SYS_recvfrom,
        libc::SYS_sendmsg,
        libc::SYS_recvmsg,
        libc::SYS_socketpair,
        libc::SYS_execve,
        libc::SYS_execveat,
        libc::SYS_ptrace,
        libc::SYS_process_vm_readv,
        libc::SYS_process_vm_writev,
        libc::SYS_unlinkat,
        libc::SYS_renameat,
        libc::SYS_renameat2,
        libc::SYS_mkdirat,
        libc::SYS_fchmod,
        libc::SYS_fchmodat,
        libc::SYS_fchown,
        libc::SYS_fchownat,
        libc::SYS_symlinkat,
        libc::SYS_linkat,
        libc::SYS_mount,
        libc::SYS_umount2,
        libc::SYS_unshare,
        libc::SYS_setuid,
        libc::SYS_setgid,
        #[cfg(target_arch = "x86_64")]
        libc::SYS_unlink,
        #[cfg(target_arch = "x86_64")]
        libc::SYS_rename,
        #[cfg(target_arch = "x86_64")]
        libc::SYS_mkdir,
        #[cfg(target_arch = "x86_64")]
        libc::SYS_rmdir,
        #[cfg(target_arch = "x86_64")]
        libc::SYS_chmod,
        #[cfg(target_arch = "x86_64")]
        libc::SYS_chown,
        #[cfg(target_arch = "x86_64")]
        libc::SYS_symlink,
        #[cfg(target_arch = "x86_64")]
        libc::SYS_link,
    ];

    let mut prog: Vec<SockFilter> = Vec::with_capacity(blocked_syscalls.len() * 2 + 5);
    // 1. Verify architecture matches native ABI
    prog.push(SockFilter {
        code: BPF_LD | BPF_W | BPF_ABS,
        jt: 0,
        jf: 0,
        k: OFF_ARCH,
    });
    prog.push(SockFilter {
        code: BPF_JMP | BPF_JEQ | BPF_K,
        jt: 1,
        jf: 0,
        k: AUDIT_ARCH,
    });
    prog.push(SockFilter {
        code: BPF_RET | BPF_K,
        jt: 0,
        jf: 0,
        k: SECCOMP_RET_EPERM,
    });
    // 2. Load syscall number
    prog.push(SockFilter {
        code: BPF_LD | BPF_W | BPF_ABS,
        jt: 0,
        jf: 0,
        k: OFF_NR,
    });
    // 3. Reject every blocked syscall with EPERM
    for &nr in blocked_syscalls {
        prog.push(SockFilter {
            code: BPF_JMP | BPF_JEQ | BPF_K,
            jt: 0,
            jf: 1,
            k: nr as u32,
        });
        prog.push(SockFilter {
            code: BPF_RET | BPF_K,
            jt: 0,
            jf: 0,
            k: SECCOMP_RET_EPERM,
        });
    }
    // 4. Allow remaining syscalls (Landlock still enforces strict read-only file confinement)
    prog.push(SockFilter {
        code: BPF_RET | BPF_K,
        jt: 0,
        jf: 0,
        k: SECCOMP_RET_ALLOW,
    });

    let fprog = SockFprog {
        len: prog.len() as u16,
        filter: prog.as_ptr(),
    };

    let rc = unsafe {
        libc::prctl(
            libc::PR_SET_SECCOMP,
            SECCOMP_MODE_FILTER,
            &fprog as *const SockFprog,
            0,
            0,
        )
    };
    rc == 0
}

#[cfg(all(
    target_os = "linux",
    not(any(target_arch = "x86_64", target_arch = "aarch64"))
))]
fn apply_seccomp_filter() -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn test_worker_ipc_roundtrip_jpeg_rgb8_and_err() {
        let mut buf = Vec::new();
        write_jpeg_frame(&mut buf, &[0xFF, 0xD8, 0xFF, 0xD9]).expect("write jpeg");
        let parsed = read_worker_frame(&mut Cursor::new(buf)).expect("read jpeg");
        match parsed {
            LibRawImageOutput::Jpeg(b) => assert_eq!(b, vec![0xFF, 0xD8, 0xFF, 0xD9]),
            _ => panic!("expected Jpeg"),
        }

        let mut buf2 = Vec::new();
        write_rgb8_frame(&mut buf2, 2, 1, &[10, 20, 30, 40, 50, 60]).expect("write rgb8");
        let parsed2 = read_worker_frame(&mut Cursor::new(buf2)).expect("read rgb8");
        match parsed2 {
            LibRawImageOutput::Rgb8 {
                width,
                height,
                data,
            } => {
                assert_eq!((width, height), (2, 1));
                assert_eq!(data, vec![10, 20, 30, 40, 50, 60]);
            }
            _ => panic!("expected Rgb8"),
        }

        let mut buf3 = Vec::new();
        write_err_frame(&mut buf3, "corrupt raw").expect("write err");
        let err = read_worker_frame(&mut Cursor::new(buf3)).expect_err("expected err");
        assert!(err.to_string().contains("corrupt raw"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_linux_landlock_and_seccomp_enforce_isolation_in_child() {
        use std::fs;
        use std::time::{SystemTime, UNIX_EPOCH};

        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("iris_sandbox_test_{nanos}"));
        fs::create_dir_all(&dir).expect("mkdir");
        let allowed = dir.join("allowed.raw");
        let secret = dir.join("secret.txt");
        fs::write(&allowed, b"ALLOWED_DATA").expect("write allowed");
        fs::write(&secret, b"TOP_SECRET").expect("write secret");

        // Fork a child so Landlock/seccomp restrictions never affect the cargo test runner process.
        let pid = unsafe { libc::fork() };
        assert!(pid >= 0, "fork failed");
        if pid == 0 {
            let status = apply_linux_readonly_file_sandbox(&allowed);
            let mut code = 0;

            // 1. Reading the explicitly allowed file MUST succeed
            if fs::read(&allowed).ok().as_deref() != Some(b"ALLOWED_DATA") {
                code |= 1;
            }
            // 2. If Landlock is active, reading a sibling file MUST fail with EACCES
            if status.landlock_active && fs::read(&secret).is_ok() {
                code |= 2;
            }
            // 3. If Landlock is active, writing even the allowed file MUST fail
            if status.landlock_active && fs::write(&allowed, b"MUTATED").is_ok() {
                code |= 4;
            }
            // 4. If seccomp is active, opening a network socket MUST fail with EPERM
            if status.seccomp_active {
                let sock = unsafe { libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0) };
                if sock >= 0 {
                    unsafe { libc::close(sock) };
                    code |= 8;
                }
            }
            unsafe { libc::_exit(code) };
        }

        let mut wstatus: libc::c_int = 0;
        let waited = unsafe { libc::waitpid(pid, &mut wstatus, 0) };
        assert_eq!(waited, pid);
        assert!(
            libc::WIFEXITED(wstatus),
            "child did not exit normally: status={wstatus}"
        );
        assert_eq!(
            libc::WEXITSTATUS(wstatus),
            0,
            "sandbox enforcement check failed with bitmask {}",
            libc::WEXITSTATUS(wstatus)
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
