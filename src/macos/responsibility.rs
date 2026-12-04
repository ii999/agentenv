//! Running agentenv as its own responsible process.
//!
//! macOS attributes privacy permissions (TCC) such as Accessibility to the
//! process it holds responsible, which is normally the application that
//! launched the command: a terminal, Claude Code, or Codex. Those hosts
//! differ, change paths on update, and may lack the permission. Desktop
//! filling therefore re-executes the current agentenv command in a child
//! spawned with `responsibility_spawnattrs_setdisclaim`, which makes the
//! signed agentenv executable responsible for itself. Its designated
//! requirement (identifier and local certificate) keeps the user's grant
//! across ordinary updates.
//!
//! Whether a process is responsible for itself is read from the operating
//! system, not from the environment. The environment carries only a
//! recursion guard, removed at startup so descendants never inherit it; it
//! stops a second re-execution and never stands in for the system's answer.

use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};

/// Recursion guard: set for the re-executed child only.
const REEXECUTED: &str = "AGENTENV_RESPONSIBLE_SELF";
/// Signals forwarded to the child, and blocked in it until its own
/// cancellation handlers are installed.
const FORWARDED: [libc::c_int; 3] = [libc::SIGINT, libc::SIGTERM, libc::SIGHUP];

static CHILD: AtomicI32 = AtomicI32::new(0);
static WAS_REEXECUTED: AtomicBool = AtomicBool::new(false);

extern "C" {
    fn responsibility_spawnattrs_setdisclaim(
        attributes: *mut libc::posix_spawnattr_t,
        disclaim: libc::c_int,
    ) -> libc::c_int;
    fn responsibility_get_pid_responsible_for_pid(pid: libc::pid_t) -> libc::pid_t;
}

/// Records and removes the recursion guard. Call once at process start,
/// before any thread or child process exists.
pub fn take_reexec_guard() {
    if std::env::var_os(REEXECUTED).is_some_and(|value| value == "1") {
        WAS_REEXECUTED.store(true, Ordering::SeqCst);
    }
    std::env::remove_var(REEXECUTED);
}

/// Whether macOS holds this process responsible for itself.
pub fn is_self_responsible() -> bool {
    // SAFETY: queries the responsibility of this process.
    unsafe {
        let pid = libc::getpid();
        responsibility_get_pid_responsible_for_pid(pid) == pid
    }
}

/// How a command that checks or uses privacy permissions must proceed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Responsibility {
    /// macOS holds this process responsible for itself; permissions it
    /// checks or uses are agentenv's own.
    Own,
    /// Re-execute through [`run_self_responsible`] first.
    Reexec,
    /// This is the re-executed child, yet macOS still attributes it to the
    /// launching process. Checking or using permissions here would report or
    /// exercise the launcher's grants, so the command must stop.
    Refused,
}

/// Whether the command may check or use permissions now. The operating
/// system's answer decides; the recursion guard only prevents a second
/// re-execution.
pub fn responsibility() -> Responsibility {
    if is_self_responsible() {
        Responsibility::Own
    } else if WAS_REEXECUTED.load(Ordering::SeqCst) {
        Responsibility::Refused
    } else {
        Responsibility::Reexec
    }
}

/// Unblocks the forwarded signals in a re-executed child. Call after the
/// command latches cancellation signals; signals that arrived earlier are
/// delivered then. Has no effect in other processes.
pub fn release_startup_signals() {
    if !WAS_REEXECUTED.load(Ordering::SeqCst) {
        return;
    }
    // SAFETY: modifies this thread's signal mask with a valid set.
    unsafe {
        let set = forwarded_set();
        libc::pthread_sigmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut());
    }
}

fn forwarded_set() -> libc::sigset_t {
    // SAFETY: the set is initialized by sigemptyset before use.
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        for signal in FORWARDED {
            libc::sigaddset(&mut set, signal);
        }
        set
    }
}

fn cstring(value: impl AsRef<std::ffi::OsStr>) -> std::io::Result<CString> {
    CString::new(value.as_ref().as_bytes())
        .map_err(|_| std::io::Error::other("an argument or environment entry contains NUL"))
}

/// Re-executes the current command line in a child that is responsible for
/// itself, forwards SIGINT, SIGTERM, and SIGHUP to it, and returns its exit
/// status (128 plus the signal number when a signal ended it). The child
/// inherits standard streams, the working directory, and the environment,
/// and starts with the forwarded signals blocked so none is lost before its
/// handlers exist.
pub fn run_self_responsible() -> std::io::Result<i32> {
    let executable = cstring(std::env::current_exe()?)?;
    let arguments = std::env::args_os()
        .map(cstring)
        .collect::<std::io::Result<Vec<_>>>()?;
    let mut environment = Vec::new();
    for (name, value) in std::env::vars_os() {
        if name == REEXECUTED {
            continue;
        }
        let mut entry = name;
        entry.push("=");
        entry.push(value);
        environment.push(cstring(entry)?);
    }
    environment.push(cstring(format!("{REEXECUTED}=1"))?);
    let mut argv: Vec<*mut libc::c_char> = arguments
        .iter()
        .map(|argument| argument.as_ptr().cast_mut())
        .collect();
    argv.push(std::ptr::null_mut());
    let mut envp: Vec<*mut libc::c_char> = environment
        .iter()
        .map(|entry| entry.as_ptr().cast_mut())
        .collect();
    envp.push(std::ptr::null_mut());

    // Forwarding is in place before the child exists. A signal that arrives
    // before its pid is known is held by the command's latch
    // (`crate::cancel::latch_signals`) and forwarded right after spawning.
    for signal in FORWARDED {
        // SAFETY: the action only reads an atomic and calls kill, both
        // async-signal-safe.
        unsafe {
            signal_hook_registry::register(signal, move || {
                let child = CHILD.load(Ordering::SeqCst);
                if child > 0 {
                    libc::kill(child, signal);
                }
            })?;
        }
    }

    // SAFETY: the attribute object is initialized before use and destroyed
    // once; argv and envp are NUL-terminated arrays of live C strings.
    let pid = unsafe {
        let mut attributes: libc::posix_spawnattr_t = std::ptr::null_mut();
        if libc::posix_spawnattr_init(&mut attributes) != 0 {
            return Err(std::io::Error::last_os_error());
        }
        let blocked = forwarded_set();
        let mut status = responsibility_spawnattrs_setdisclaim(&mut attributes, 1);
        if status == 0 {
            status = libc::posix_spawnattr_setsigmask(&mut attributes, &blocked);
        }
        if status == 0 {
            status = libc::posix_spawnattr_setflags(
                &mut attributes,
                libc::POSIX_SPAWN_SETSIGMASK as libc::c_short,
            );
        }
        let mut pid: libc::pid_t = 0;
        if status == 0 {
            status = libc::posix_spawn(
                &mut pid,
                executable.as_ptr(),
                std::ptr::null(),
                &attributes,
                argv.as_ptr(),
                envp.as_ptr(),
            );
        }
        libc::posix_spawnattr_destroy(&mut attributes);
        if status != 0 {
            return Err(std::io::Error::from_raw_os_error(status));
        }
        pid
    };
    CHILD.store(pid, Ordering::SeqCst);
    if let Some(signal) = crate::cancel::signal_received() {
        // SAFETY: signals the child this function spawned. A signal that
        // also reached the action above arrives twice; the child acts on
        // the first.
        unsafe {
            libc::kill(pid, signal);
        }
    }
    let mut status = 0;
    loop {
        // SAFETY: waits for the child this function spawned.
        let waited = unsafe { libc::waitpid(pid, &mut status, 0) };
        if waited == pid {
            break;
        }
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::EINTR) {
            return Err(error);
        }
    }
    CHILD.store(0, Ordering::SeqCst);
    Ok(if libc::WIFEXITED(status) {
        libc::WEXITSTATUS(status)
    } else if libc::WIFSIGNALED(status) {
        128 + libc::WTERMSIG(status)
    } else {
        1
    })
}
