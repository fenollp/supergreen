use std::process::Stdio;

use anyhow::{Result, anyhow, bail, ensure};
use tokio::process::Command;

use super::Check;
use crate::{green::Green, md::ContextDir};

pub(super) const BWRAP_OVERLAY: Check = Check {
    name: "bubblewrap runs as root over layers",
    expected: "bwrap mounts an overlay as the root of a user namespace, and runs as uid 0 there, writing to the upper layer",
    why: "Stages are stacks of directories (their image's files, then a directory per stage), each RUN writing to its own through an overlay mount, as root in a namespace of its own. That needs unprivileged user namespaces and overlayfs in them (Linux 5.11+).",
    fixes: &[
        "Allow unprivileged user namespaces: `sudo sysctl -w kernel.unprivileged_userns_clone=1` (Debian), `sudo sysctl -w kernel.apparmor_restrict_unprivileged_userns=0` (Ubuntu)",
        "Upgrade bubblewrap (0.10+ has overlays) and Linux (5.11+ mounts overlays in user namespaces)",
    ],
    builder: false,
};

/// Runs the host's `id` as root, over a lower layer, then looks at what it wrote.
pub(super) async fn bubblewrap_runs_as_root_over_layers(green: &mut Green) -> Result<()> {
    let bwrap = green.runner.executable()?;
    let dir =
        std::env::temp_dir().join(format!("cargo-green-doctor-bwrap-{}", ContextDir::nonce()?));
    let (lower, upper, work) = (dir.join("lower"), dir.join("upper"), dir.join("work"));
    for d in [&lower, &upper, &work] {
        std::fs::create_dir_all(d)
            .map_err(|e| anyhow!("Failed `mkdir -p {}`: {e}", d.display()))?;
    }
    std::fs::write(lower.join("below"), "")?;

    let out = Command::new(bwrap)
        .args(["--die-with-parent", "--unshare-all", "--uid", "0", "--gid", "0"])
        .arg("--overlay-src")
        .arg(&lower)
        .arg("--overlay")
        .arg(&upper)
        .arg(&work)
        .arg("/")
        .args(["--ro-bind", "/usr", "/usr", "--ro-bind-try", "/lib", "/lib"])
        .args(["--ro-bind-try", "/lib64", "/lib64", "--ro-bind-try", "/bin", "/bin"])
        .args(["--dev", "/dev", "--proc", "/proc", "--clearenv"])
        .args(["/bin/sh", "-c", "test -e /below && id -u >/uid"])
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output()
        .await;
    let uid = std::fs::read_to_string(upper.join("uid"));
    let _ = Command::new("chmod").arg("-R").arg("u+rwX").arg(&dir).status().await;
    let _ = std::fs::remove_dir_all(&dir);

    let out = out.map_err(|e| anyhow!("Failed starting {bwrap}: {e}"))?;
    if !out.status.success() {
        bail!("{bwrap} failed ({}): {}", out.status, String::from_utf8_lossy(&out.stderr))
    }
    let uid = uid.map_err(|e| anyhow!("Nothing written to the upper layer: {e}"))?;
    ensure!(uid.trim() == "0", "Ran as uid {uid:?}, not 0");
    Ok(())
}
