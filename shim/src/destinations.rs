//! No network for the VM, held by the kernel.
//!
//! A guest has no socket of its own: `launch` gives it none, and its
//! confinement refuses the VMM a socket of its own. [`none`] is the
//! backstop under both: programs attached to the VM's cgroup refuse every
//! IPv4 and IPv6 connect and every UDP send of its processes. They stay for
//! as long as the cgroup does and are not the VMM's to remove: it has no
//! `bpf` call, and no privilege.
//!
//! Loading them takes root. A shim that is not root (rootless) has the
//! launcher's and its confinement's refusal alone.
//!
//! Derived from Fenders' `fenders-node` (Apache-2.0; see NOTICE).
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::Path;

/// `struct bpf_insn`.
#[repr(C)]
#[derive(Clone, Copy)]
struct Insn {
    code: u8,
    registers: u8,
    offset: i16,
    immediate: i32,
}

/// The program: `r0 = 0; exit`, a refusal.
const REFUSE: [Insn; 2] = [
    Insn {
        code: 0xb7,
        registers: 0,
        offset: 0,
        immediate: 0,
    },
    Insn {
        code: 0x95,
        registers: 0,
        offset: 0,
        immediate: 0,
    },
];

const PROG_LOAD: libc::c_long = 5;
const PROG_ATTACH: libc::c_long = 8;
const CGROUP_SOCK_ADDR: u32 = 18;
const INET4_CONNECT: u32 = 10;
const INET6_CONNECT: u32 = 11;
const UDP4_SENDMSG: u32 = 14;
const UDP6_SENDMSG: u32 = 15;

fn bpf(command: libc::c_long, attr: &[u8; 128]) -> std::io::Result<i32> {
    match unsafe { libc::syscall(libc::SYS_bpf, command, attr.as_ptr(), attr.len()) } {
        -1 => Err(std::io::Error::last_os_error()),
        value => Ok(value as i32),
    }
}

fn load(code: &[Insn], attach: u32) -> std::io::Result<OwnedFd> {
    // `union bpf_attr` for BPF_PROG_LOAD: the fields used, the rest zero.
    let mut attr = [0u8; 128];
    attr[0..4].copy_from_slice(&CGROUP_SOCK_ADDR.to_ne_bytes());
    attr[4..8].copy_from_slice(&(code.len() as u32).to_ne_bytes());
    attr[8..16].copy_from_slice(&(code.as_ptr() as u64).to_ne_bytes());
    attr[16..24].copy_from_slice(&(c"GPL".as_ptr() as u64).to_ne_bytes());
    attr[68..72].copy_from_slice(&attach.to_ne_bytes());
    bpf(PROG_LOAD, &attr).map(|fd| unsafe { OwnedFd::from_raw_fd(fd) })
}

/// From now on, a process in `cgroup` connects no socket and sends no
/// datagram anywhere, IPv4 or IPv6.
pub fn none(cgroup: &Path) -> std::io::Result<()> {
    let directory = std::fs::File::open(cgroup)?;
    for attach in [INET4_CONNECT, UDP4_SENDMSG, INET6_CONNECT, UDP6_SENDMSG] {
        let loaded = load(&REFUSE, attach)?;
        // BPF_PROG_ATTACH: target_fd, attach_bpf_fd, attach_type.
        let mut attr = [0u8; 128];
        attr[0..4].copy_from_slice(&directory.as_raw_fd().to_ne_bytes());
        attr[4..8].copy_from_slice(&loaded.as_raw_fd().to_ne_bytes());
        attr[8..12].copy_from_slice(&attach.to_ne_bytes());
        bpf(PROG_ATTACH, &attr)?;
    }
    Ok(())
}
