use anyhow::{Result, ensure};

use super::{
    Check,
    buildkit::{exported, text_of},
};
use crate::{build::SOURCE_DATE_EPOCH, green::Green, md::ContextDir};

pub(super) const NIX_STORE_FOUND: Check = Check {
    name: "nix-store is next to nix-build",
    expected: "nix-store runs, from the directory of the nix-build in use",
    why: "Each build's output gets read back from the Nix store with `nix-store --dump`, to be turned into a result.",
    fixes: &[
        "Install Nix: https://nixos.org/download/ (on Debian/Ubuntu: `sudo apt install nix-setup-systemd`)",
    ],
    builder: false,
};

pub(super) const NIX_SANDBOXED: Check = Check {
    name: "Nix builds are sandboxed",
    expected: "a build sees only its inputs of the Nix store, and not Nix's own state",
    why: "Results are only as reproducible as their builds are isolated: unsandboxed builds see the host, and its network.",
    fixes: &[
        "Set `sandbox = true` in /etc/nix/nix.conf (or in nix.settings, on NixOS) then restart nix-daemon",
    ],
    builder: false,
};

pub(super) const NIX_BWRAP: Check = Check {
    name: "bubblewrap runs within Nix builds",
    expected: "bwrap, run in a build, makes the guest root and paths our stages run at, as uid 0",
    why: "Stages run at the same paths as with BuildKit (/target, /usr/local/cargo, ...) so their outputs are the same bits: bwrap lays these paths out, using user namespaces within Nix's sandbox. Also fetches the pinned nixpkgs, and reads an output back as builds do.",
    fixes: &[
        "Allow unprivileged user namespaces: `sudo sysctl -w kernel.unprivileged_userns_clone=1` (Debian), `sudo sysctl -w kernel.apparmor_restrict_unprivileged_userns=0` (Ubuntu)",
        "Check that nixpkgs can be downloaded (from github.com)",
    ],
    builder: false,
};

/// Asks for nix-store's version, the way builds call it.
pub(super) async fn nix_store_found(green: &mut Green) -> Result<()> {
    green.nix_store_version().await.map(|_| ())
}

/// Nix's own state (`/nix/var/nix`) isn't in a sandbox: only the store paths of inputs are.
pub(super) async fn nix_builds_are_sandboxed(green: &mut Green) -> Result<()> {
    let expr = format!(
        r#"derivation {{
  name = "cargo-green-doctor-sandbox";
  system = builtins.currentSystem;
  builder = "/bin/sh";
  args = [ "-c" "if [ -e /nix/var/nix ]; then echo Unsandboxed: sees /nix/var/nix; exit 1; fi; echo {nonce} >$out" ];
}}"#,
        nonce = ContextDir::nonce()?,
    );
    let _ = green.nix_build_expr(&expr).await?;
    Ok(())
}

/// bwrap makes a root of a build dir then runs as root in it, as `lib.nix`'s `run` does. Then
/// its output gets read back as builds' are.
pub(super) async fn bubblewrap_runs_within_nix_builds(green: &mut Green) -> Result<()> {
    let expr = format!(
        r#"let pkgs = import nixpkgs {{ }}; in
pkgs.runCommand "cargo-green-doctor-bwrap" {{ nativeBuildInputs = [ pkgs.bubblewrap ]; }} ''
  mkdir -p root/target/release root/usr/bin
  ln -s ${{pkgs.coreutils}}/bin/id root/usr/bin/id
  bwrap --bind root / --ro-bind /nix/store /nix/store --dev /dev --proc /proc --tmpfs /tmp \
    --unshare-all --uid 0 --gid 0 --clearenv --chdir /target/release \
    /usr/bin/id -u >root/target/release/uid
  mkdir -p $out/deps
  echo {nonce} >$out/deps/nonce
  mv root/target/release/uid $out/deps/
  ln -s uid $out/deps/link
''"#,
        nonce = ContextDir::nonce()?,
    );
    let path = green.nix_build_expr(&expr).await?;
    let exported = exported(&green.nix_exported(&path).await?, true).await?;
    ensure!(text_of(&exported, "deps/uid")?.trim() == "0", "Not uid 0: {exported:?}");
    for (name, (mtime, _)) in &exported {
        ensure!(*mtime == SOURCE_DATE_EPOCH, "{name} isn't timestamped {SOURCE_DATE_EPOCH}");
    }
    let names: Vec<_> = exported.keys().map(String::as_str).collect();
    ensure!(names == ["deps", "deps/link", "deps/nonce", "deps/uid"], "Exported {names:?}");
    Ok(())
}
