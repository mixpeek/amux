//! What a sealed worker may not ask the kernel for.
//!
//! The boundary (customer_isolation.rs) hides files and processes, and the kernel under it is still the machine's. This is a
//! filter on system calls, put on by the program that starts the worker (sealed_net.rs), just before the worker takes its
//! place. It cannot be taken off, and everything the worker starts has it.
//!
//! Refused, with "operation not permitted": typing into a terminal from inside it (TIOCSTI), the kernel's key store, loading
//! programs into the kernel, watching or reading other processes, mounting, and io_uring, which would do several of these
//! without asking here. A user namespace of its own is refused too, unless this worker's CLI runs its own sandbox, which is
//! made of one. `clone3` answers "not there", since a filter cannot read its flags; programs then use `clone`, which it can.
#![cfg(target_os = "linux")]
use libc::{c_long, sock_filter, sock_fprog};

const ALLOW: u32 = 0x7fff_0000;
const ERRNO: u32 = 0x0005_0000;
const KILL: u32 = 0x8000_0000;
const NEW_USER: u32 = 0x1000_0000;
#[cfg(target_arch = "x86_64")]
const ARCH: u32 = 0xC000_003E;
#[cfg(target_arch = "aarch64")]
const ARCH: u32 = 0xC000_00B7;
const TIOCSTI: u32 = 0x5412;
const TIOCLINUX: u32 = 0x541C;

const NEVER: &[c_long] = &[
    libc::SYS_keyctl, libc::SYS_add_key, libc::SYS_request_key, libc::SYS_bpf, libc::SYS_userfaultfd, libc::SYS_perf_event_open,
    libc::SYS_ptrace, libc::SYS_process_vm_readv, libc::SYS_process_vm_writev, libc::SYS_kexec_load, libc::SYS_init_module,
    libc::SYS_finit_module, libc::SYS_delete_module, libc::SYS_open_by_handle_at, libc::SYS_io_uring_setup, libc::SYS_io_uring_enter,
    libc::SYS_io_uring_register,
];
/// What a sandbox inside this one is made with.
const NESTING: &[c_long] = &[libc::SYS_mount, libc::SYS_umount2, libc::SYS_pivot_root, libc::SYS_setns, libc::SYS_open_tree, libc::SYS_move_mount, libc::SYS_fsopen, libc::SYS_mount_setattr];

fn op(code: u32, k: u32, jt: u8, jf: u8) -> sock_filter {
    sock_filter { code: code as u16, jt, jf, k }
}
fn load(at: u32) -> sock_filter {
    op(libc::BPF_LD | libc::BPF_W | libc::BPF_ABS, at, 0, 0)
}
fn is(k: u32, jt: u8, jf: u8) -> sock_filter {
    op(libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K, k, jt, jf)
}
fn ret(v: u32) -> sock_filter {
    op(libc::BPF_RET | libc::BPF_K, v, 0, 0)
}
fn no(e: i32) -> sock_filter {
    ret(ERRNO | e as u32)
}

/// Offsets in `seccomp_data`: the call's number, the machine it is for, and the low half of argument `n`.
const NR: u32 = 0;
const MACHINE: u32 = 4;
fn arg(n: u32) -> u32 {
    16 + 8 * n
}

fn program(nested: bool) -> Vec<sock_filter> {
    let mut p = vec![load(MACHINE), is(ARCH, 1, 0), ret(KILL), load(NR)];
    // The other numbering x86-64 has for the same calls, which would pass every line below.
    #[cfg(target_arch = "x86_64")]
    p.extend([op(libc::BPF_JMP | libc::BPF_JGE | libc::BPF_K, 0x4000_0000, 0, 1), ret(KILL)]);
    for n in NEVER.iter().chain(if nested { &[][..] } else { NESTING }) {
        p.extend([is(*n as u32, 0, 1), no(libc::EPERM)]);
    }
    p.extend([is(libc::SYS_ioctl as u32, 0, 5), load(arg(1)), is(TIOCSTI, 1, 0), is(TIOCLINUX, 0, 1), no(libc::EPERM), ret(ALLOW)]);
    if !nested {
        p.extend([is(libc::SYS_clone3 as u32, 0, 1), no(libc::ENOSYS)]);
        for n in [libc::SYS_clone, libc::SYS_unshare] {
            p.extend([is(n as u32, 0, 4), load(arg(0)), op(libc::BPF_JMP | libc::BPF_JSET | libc::BPF_K, NEW_USER, 0, 1), no(libc::EPERM), ret(ALLOW)]);
        }
    }
    p.push(ret(ALLOW));
    p
}

/// Put the filter on this thread and whatever it becomes. Called with one thread running.
pub(crate) fn hold(nested: bool) -> std::io::Result<()> {
    put_on(&program(nested))
}

fn put_on(p: &[sock_filter]) -> std::io::Result<()> {
    let prog = sock_fprog { len: p.len() as u16, filter: p.as_ptr().cast_mut() };
    // SAFETY: both calls read their arguments only, and `prog` points at `p`, which outlives them.
    unsafe {
        if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0
            || libc::prctl(libc::PR_SET_SECCOMP, libc::SECCOMP_MODE_FILTER as libc::c_ulong, &prog as *const sock_fprog) != 0
        {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::CommandExt;

    /// What `call` answers in a new process that has the filter: its error, or 0.
    fn answers(nested: bool, call: fn() -> c_long) -> i32 {
        let p = program(nested);
        let mut c = std::process::Command::new("/bin/true");
        // SAFETY: only system calls between fork and exec.
        unsafe {
            c.pre_exec(move || {
                put_on(&p)?;
                let e = if call() < 0 { std::io::Error::last_os_error().raw_os_error().unwrap_or(0) } else { 0 };
                // The error a refused start carries is the only word a child has for its parent. 200 stands for "it worked".
                Err(std::io::Error::from_raw_os_error(if e == 0 { 200 } else { e }))
            });
        }
        let e = c.spawn().err().and_then(|e| e.raw_os_error()).expect("the child reports");
        if e == 200 { 0 } else { e }
    }

    #[test]
    fn what_a_worker_has_no_business_with_is_refused() {
        // SAFETY: each is asked with arguments that change nothing.
        assert_eq!(answers(false, || unsafe { libc::ioctl(0, libc::TIOCSTI, c"x".as_ptr()) as c_long }), libc::EPERM);
        assert_eq!(answers(false, || unsafe { libc::syscall(libc::SYS_keyctl, 0, 0, 0) }), libc::EPERM);
        assert_eq!(answers(false, || unsafe { libc::syscall(libc::SYS_ptrace, 0, 0, 0, 0) }), libc::EPERM);
        assert_eq!(answers(false, || unsafe { libc::syscall(libc::SYS_unshare, NEW_USER as c_long) }), libc::EPERM);
        assert_eq!(answers(false, || unsafe { libc::syscall(libc::SYS_clone3, 0, 0) }), libc::ENOSYS);
        // What an ordinary program asks is answered by the kernel, not by the filter.
        assert_eq!(answers(false, || unsafe { libc::syscall(libc::SYS_unshare, 0 as c_long) }), 0);
        assert_eq!(answers(false, || unsafe { libc::getppid() as c_long }), 0);
        // With a sandbox of its own the CLI still has the first of these refused, and clone3 is the kernel's to answer.
        assert_eq!(answers(true, || unsafe { libc::ioctl(0, libc::TIOCSTI, c"x".as_ptr()) as c_long }), libc::EPERM);
        assert_ne!(answers(true, || unsafe { libc::syscall(libc::SYS_clone3, 0, 0) }), libc::ENOSYS);
    }

    #[test]
    fn an_ordinary_program_still_starts_others_and_runs_threads() {
        let p = program(false);
        let mut c = std::process::Command::new("/bin/sh");
        c.args(["-c", "echo one | cat; (sleep 0; echo two)"]);
        // SAFETY: only system calls between fork and exec.
        unsafe { c.pre_exec(move || put_on(&p)) };
        let o = c.output().unwrap();
        assert!(o.status.success());
        assert_eq!(String::from_utf8_lossy(&o.stdout), "one\ntwo\n");
    }
}
