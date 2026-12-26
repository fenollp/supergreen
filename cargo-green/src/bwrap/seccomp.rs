//! Chowns that succeed, doing nothing, in a namespace of one uid: there, as root, files are all
//! root's anyway, and the kernel refuses ids it maps to no one (`EINVAL`). Debian packages' scripts
//! give files to their own users and groups (eg. dbus's postinst gives its launch helper to group
//! `messagebus`, through `dpkg-statoverride`): installing them would fail.
//!
//! Within Nix's sandbox, chmods setting setuid or setgid bits succeed too, doing nothing: its own
//! filter refuses these (`EPERM`), as its store has none of them (see `lib.nix`).
//!
//! A seccomp filter (classic BPF, as bwrap's `--seccomp` takes it): these syscalls return 0.
//! It wins over Nix's: of filters returning the same action, the last one installed decides.

/// `BPF_LD | BPF_W | BPF_ABS`
const LD_W_ABS: u16 = 0x20;
/// `BPF_JMP | BPF_JEQ | BPF_K`
const JEQ_K: u16 = 0x15;
/// `BPF_JMP | BPF_JSET | BPF_K`
const JSET_K: u16 = 0x45;
/// `BPF_RET | BPF_K`
const RET_K: u16 = 0x06;
/// `SECCOMP_RET_ALLOW`
const ALLOW: u32 = 0x7fff_0000;
/// `SECCOMP_RET_ERRNO`, of errno 0: the syscall returns 0, having done nothing
const SUCCEED: u32 = 0x0005_0000;
/// Where `struct seccomp_data` holds the syscall's number
const NR: u32 = 0;
/// Where `struct seccomp_data` holds the syscall's architecture
const ARCH: u32 = 4;
/// Where `struct seccomp_data` holds the low half of the syscall's `i`th argument (little endian)
const fn arg(i: u32) -> u32 {
    16 + 8 * i
}
/// `S_ISUID | S_ISGID`
const SETIDS: u32 = 0o6000;

/// A syscall's architecture (`AUDIT_ARCH_*`) and numbers
struct Abi {
    arch: u32,
    /// `chown`, `fchown`, `lchown`, `fchownat`
    chowns: &'static [u32],
    /// `chmod`, `fchmod`, with the mode as 2nd argument
    chmods: &'static [u32],
    /// `fchmodat`, `fchmodat2`, with the mode as 3rd argument
    chmodats: &'static [u32],
}

#[cfg(target_arch = "x86_64")]
const ABI: Option<Abi> = Some(Abi {
    arch: 0xc000_003e,
    chowns: &[92, 93, 94, 260],
    chmods: &[90, 91],
    chmodats: &[268, 452],
});
#[cfg(target_arch = "aarch64")]
const ABI: Option<Abi> =
    Some(Abi { arch: 0xc000_00b7, chowns: &[54, 55], chmods: &[52], chmodats: &[53, 452] });
#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
const ABI: Option<Abi> = None;

/// Where a jump goes
#[derive(Clone, Copy)]
enum To {
    Next,
    Allow,
    Succeed,
    /// Checking the mode of the `i`th argument
    Mode(u32),
}

/// The filter, as bytes of `struct sock_filter`s: `None` on architectures we don't know of.
/// With `setids`, chmods setting setuid or setgid bits succeed too.
#[must_use]
pub(crate) fn chowns_succeed(setids: bool) -> Option<Vec<u8>> {
    let Abi { arch, chowns, chmods, chmodats } = ABI?;

    // Instructions, with jumps to labels
    let mut prog: Vec<(u16, To, To, u32)> = vec![];
    let ins = |code, k| (code, To::Next, To::Next, k);
    prog.push(ins(LD_W_ABS, ARCH));
    // Other architectures' syscalls (eg. x32's) go on as they are
    prog.push((JEQ_K, To::Next, To::Allow, arch));
    prog.push(ins(LD_W_ABS, NR));
    prog.extend(chowns.iter().map(|nr| (JEQ_K, To::Succeed, To::Next, *nr)));
    if setids {
        prog.extend(chmods.iter().map(|nr| (JEQ_K, To::Mode(1), To::Next, *nr)));
        prog.extend(chmodats.iter().map(|nr| (JEQ_K, To::Mode(2), To::Next, *nr)));
    }
    // BPF jumps forward only: what checks modes comes after, then where all jumps end
    prog.push(ins(RET_K, ALLOW));
    let modes: &[u32] = if setids { &[1, 2] } else { &[] };
    let at_mode = prog.len();
    for i in modes {
        prog.push(ins(LD_W_ABS, arg(*i)));
        prog.push((JSET_K, To::Succeed, To::Allow, SETIDS));
    }
    let allow = prog.len();
    prog.push(ins(RET_K, ALLOW));
    prog.push(ins(RET_K, SUCCEED));

    let target = |to| match to {
        To::Next => None,
        To::Allow => Some(allow),
        To::Succeed => Some(allow + 1),
        To::Mode(i) => {
            Some(at_mode + 2 * modes.iter().position(|m| *m == i).expect("PROOF: listed"))
        }
    };
    let mut bytes = vec![];
    for (at, (code, jt, jf, k)) in prog.into_iter().enumerate() {
        let off =
            |to| target(to).map_or(0, |t: usize| u8::try_from(t - at - 1).expect("PROOF: short"));
        bytes.extend(code.to_ne_bytes());
        bytes.extend([off(jt), off(jf)]);
        bytes.extend(k.to_ne_bytes());
    }
    Some(bytes)
}

#[cfg(test)]
mod tests {
    use std::{
        fmt::Write as _,
        process::Command,
        sync::atomic::{AtomicUsize, Ordering},
    };

    use super::chowns_succeed;

    /// As `printf` writes it: `\xHH`s
    fn as_printf(bytes: &[u8]) -> String {
        bytes.iter().fold(String::new(), |mut s, b| {
            let _ = write!(s, "\\x{b:02x}");
            s
        })
    }

    /// `lib.nix` holds it as is: Nix has no other way to write bytes
    #[cfg(target_arch = "x86_64")]
    #[test]
    fn the_nix_runner_has_the_same_filter() {
        let printf = as_printf(&chowns_succeed(true).unwrap());
        assert!(include_str!("../nix/lib.nix").contains(&format!("printf '{printf}'")), "{printf}");
    }

    /// Runs `script` in bwrap, as uid 0 of a namespace of one uid, with the filter if `setids`
    /// is given. `None` where bwrap can't run (no unprivileged user namespaces).
    fn bwrap(filter: Option<bool>, script: &str) -> Option<(bool, String)> {
        let bwrap = which::which("bwrap").ok()?;
        // Unique: tests may share a process (e.g. cargo test)
        static CALLS: AtomicUsize = AtomicUsize::new(0);
        let call = CALLS.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir()
            .join(format!("cargo-green-test-seccomp-{}-{call}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let bpf = dir.join("filter.bpf");
        std::fs::write(&bpf, filter.and_then(chowns_succeed).unwrap_or_default()).unwrap();
        let mut cmd = Command::new("/bin/sh");
        cmd.arg("-c").arg(r#"exec "$@" 9<"$0""#).arg(&bpf).arg(&bwrap);
        cmd.args(["--ro-bind", "/", "/", "--tmpfs", "/tmp", "--dev", "/dev"]);
        cmd.args(["--unshare-all", "--uid", "0", "--gid", "0"]);
        if filter.is_some() {
            cmd.args(["--seccomp", "9"]);
        }
        cmd.args(["/bin/sh", "-c", script]);
        let out = cmd.output().unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        if stderr.contains("bwrap:") {
            return None;
        }
        Some((out.status.success(), String::from_utf8_lossy(&out.stdout).into_owned() + &stderr))
    }

    const CHOWN: &str =
        "umask 022 && touch /tmp/f && chown 1:4 /tmp/f && stat -c '%u:%g %a' /tmp/f";
    const CHMODS: &str = "umask 022 && touch /tmp/f && chmod 4754 /tmp/f && stat -c %a /tmp/f && chmod 700 /tmp/f && stat -c %a /tmp/f";

    #[test]
    fn chowns_to_unmapped_ids_succeed() {
        let Some((ok, out)) = bwrap(None, CHOWN) else { return };
        assert!(!ok, "the kernel refuses ids it maps to no one: {out}");
        for setids in [false, true] {
            let (ok, out) = bwrap(Some(setids), CHOWN).unwrap();
            assert!(ok, "{out}");
            assert_eq!(out, "0:0 644\n", "still root's");
        }
    }

    #[test]
    fn setid_chmods_succeed_doing_nothing_only_if_asked() {
        let Some((ok, out)) = bwrap(Some(false), CHMODS) else { return };
        assert!(ok, "{out}");
        assert_eq!(out, "4754\n700\n");
        let (ok, out) = bwrap(Some(true), CHMODS).unwrap();
        assert!(ok, "{out}");
        assert_eq!(out, "644\n700\n", "other chmods go on");
    }
}
