# cargo-green's Nix runner: builds what a Containerfile's stages would, at the same guest paths.
{ nixpkgs }:
let
  pkgs = import nixpkgs { };
  inherit (pkgs) lib;

  # The usual tools a Debian base has, at the usual places
  tools = pkgs.buildEnv {
    name = "cargo-green-tools";
    paths = with pkgs; [
      coreutils
      findutils
      gnugrep
      gnused
      gawk
      diffutils
      gnutar
      gzip
      stdenv.cc
    ];
    pathsToLink = [ "/bin" ];
  };
  fhs = pkgs.runCommand "cargo-green-fhs" { } ''
    mkdir -p $out/usr/bin $out/usr/lib64
    for f in ${tools}/bin/*; do ln -s "$f" $out/usr/bin/; done
    ln -s ${pkgs.dash}/bin/dash $out/usr/bin/sh
    ln -s ${pkgs.glibc}/lib/ld-linux-x86-64.so.2 $out/usr/lib64/
  '';
in
rec {
  # Official Rust distribution archives, as the base ADDs them: same rustc, same std, same outputs.
  toolchain =
    {
      name, # e.g. 1.94.0-x86_64-unknown-linux-gnu
      srcs, # [ { url; sha256; } ]
    }:
    let
      fetched = map (src: pkgs.fetchurl { inherit (src) url sha256; }) srcs;
    in
    # Patched for Nix to run them: what rustc emits doesn't depend on how it was loaded.
    # Not std's libraries (outputs link against them): only what runs.
    pkgs.runCommand "rust-${name}"
      {
        nativeBuildInputs = [ pkgs.autoPatchelfHook ];
        buildInputs = [
          pkgs.zlib
          pkgs.stdenv.cc.cc.lib
        ];
        dontAutoPatchelf = true;
      }
      ''
        mkdir -p $out
        for src in ${lib.concatStringsSep " " fetched}; do
          tar -xJf "$src"
          for dir in */; do
            for comp in $(cat "$dir/components"); do cp -a "$dir/$comp/." $out/; done
            rm -rf "$dir"
          done
        done
        autoPatchelf $(find $out -type f \( -perm -u+x -o -name '*.so*' \) -not -path "$out/lib/rustlib/*/lib/*")
      '';

  # An image layer, as its registry serves it: fixed by its digest, so fetched with network.
  blob =
    {
      url, # .../v2/<repo>/blobs/sha256:<hex>
      repo,
      sha256,
    }:
    pkgs.stdenvNoCC.mkDerivation {
      name = "blob-${sha256}";
      outputHashMode = "flat";
      outputHashAlgo = "sha256";
      outputHash = sha256;
      nativeBuildInputs = [ pkgs.curl ];
      SSL_CERT_FILE = "${pkgs.cacert}/etc/ssl/certs/ca-bundle.crt";
      impureEnvVars = lib.fetchers.proxyImpureEnvVars;
      buildCommand = ''
        auth=()
        code=$(curl -sS -o /dev/null -D headers -w '%{http_code}' ${url})
        if [ "$code" = 401 ]; then
          # Anonymous pull token, from what `WWW-Authenticate: Bearer realm=..,service=..` says
          h=$(grep -i '^www-authenticate:' headers | tr -d '\r')
          realm=$(echo "$h" | sed -n 's/.*realm="\([^"]*\)".*/\1/p')
          service=$(echo "$h" | sed -n 's/.*service="\([^"]*\)".*/\1/p')
          token=$(curl -fsSL "$realm?service=$service&scope=repository:${repo}:pull" \
            | sed -n 's/.*"\(access_\)\{0,1\}token" *: *"\([^"]*\)".*/\2/p' | head -n1)
          auth=(-H "Authorization: Bearer $token")
        fi
        curl -fsSL "''${auth[@]}" -o $out ${url}
      '';
    };

  # An image's files: its layers applied in order, whiteouts first (as the bwrap runner does).
  image =
    { name, blobs }:
    pkgs.runCommand "image-${name}"
      {
        nativeBuildInputs = [
          pkgs.gnutar
          pkgs.gzip
          pkgs.zstd
        ];
      }
      ''
        mkdir $out
        for blob in ${lib.concatStringsSep " " blobs}; do
          tar -tf "$blob" | while IFS= read -r p; do
            p=''${p#./}; d=$(dirname "$p"); n=$(basename "$p")
            case "$n" in
              .wh..wh..opq) find "$out/$d" -mindepth 1 -maxdepth 1 -exec rm -rf {} + ;;
              .wh.*) rm -rf "$out/$d/''${n#.wh.}" ;;
            esac
          done
          # The store forbids setuid & setgid bits: modes are kept but for these
          (umask 0 && tar -xf "$blob" -C $out --no-same-owner --no-same-permissions --delay-directory-restore \
            --exclude='.wh.*' --exclude='./dev/*' --exclude='dev/*')
          chmod -R u+w $out
        done
      '';

  # A stage FROM scratch of ADD --checksum=sha256:<hex>s: [ { url; sha256; dst; file; unpack; } ].
  # A dst ending with / is a directory: a download goes in it, as `file` (what BuildKit names it).
  adds =
    { name, files }:
    pkgs.runCommand name { nativeBuildInputs = [ pkgs.xz ]; } (
      "mkdir $out\n"
      + lib.concatMapStrings (
        f:
        let
          src = pkgs.fetchurl { inherit (f) url sha256; };
          dst = if lib.hasSuffix "/" f.dst then "${f.dst}${f.file}" else f.dst;
        in
        if f.unpack then
          ''
            mkdir -p "$out${f.dst}"
            tar -xf ${src} -C "$out${f.dst}" --no-same-owner
          ''
        else
          ''
            mkdir -p "$(dirname "$out${dst}")"
            cp ${src} "$out${dst}"
            chmod 0600 "$out${dst}"
          ''
      ) files
    );

  # Chowns succeed, doing nothing, in a namespace of one uid, and so do chmods setting setuid or
  # setgid bits, which Nix's sandbox refuses (see cargo-green's bwrap/seccomp.rs)
  chownsSucceed = pkgs.runCommand "cargo-green-chowns-succeed.bpf" { } ''
    printf '\x20\x00\x00\x00\x04\x00\x00\x00\x15\x00\x00\x0e\x3e\x00\x00\xc0\x20\x00\x00\x00\x00\x00\x00\x00\x15\x00\x0d\x00\x5c\x00\x00\x00\x15\x00\x0c\x00\x5d\x00\x00\x00\x15\x00\x0b\x00\x5e\x00\x00\x00\x15\x00\x0a\x00\x04\x01\x00\x00\x15\x00\x04\x00\x5a\x00\x00\x00\x15\x00\x03\x00\x5b\x00\x00\x00\x15\x00\x04\x00\x0c\x01\x00\x00\x15\x00\x03\x00\xc4\x01\x00\x00\x06\x00\x00\x00\x00\x00\xff\x7f\x20\x00\x00\x00\x18\x00\x00\x00\x45\x00\x03\x02\x00\x0c\x00\x00\x20\x00\x00\x00\x20\x00\x00\x00\x45\x00\x01\x00\x00\x0c\x00\x00\x06\x00\x00\x00\x00\x00\xff\x7f\x06\x00\x00\x00\x00\x00\x05\x00' >$out
  '';

  # How apt drops privileges can't work in a namespace of one uid
  aptConf = pkgs.writeText "00cargo-green" ''
    APT::Sandbox::User "root";
  '';

  # A COPY { srcs; dst; chmod ? null; excludes ? [ ]; } into $out, srcs being globs. As the bwrap
  # runner does: a directory gives its contents, a file itself.
  copyInto =
    c:
    let
      q = lib.escapeShellArg;
    in
    lib.concatMapStrings (src: ''
      for f in ${src}; do
        [ -e "$f" ] || [ -L "$f" ] || continue
        staged=$(mktemp -d)
        if [ -d "$f" ] && [ ! -L "$f" ]; then
          cp -a "$f"/. $staged/ && chmod -R u+w $staged
          ${lib.concatMapStrings (ex: "rm -rf $staged/${ex}\n") (c.excludes or [ ])}
          ${lib.optionalString (c.chmod or null != null) "chmod -R ${c.chmod} $staged"}
          mkdir -p $out${q c.dst}
          cp -a $staged/. $out${q c.dst}/
        else
          cp -a "$f" $staged/ && chmod -R u+w $staged
          ${lib.optionalString (c.chmod or null != null) "chmod -R ${c.chmod} $staged"}
          mkdir -p "$(dirname $out${q c.dst}x)"
          cp -a $staged/"$(basename "$f")" $out${q c.dst}
        fi
        rm -rf $staged
      done
    '') c.srcs;

  # A Rust base: an image's files, then its RUNs (that need no network: what they install is
  # pinned) and COPYs, as BuildKit would. All of it, unlike `toolchain`: so what gets built atop
  # it is the same bits as with BuildKit, linked outputs included.
  base =
    {
      name,
      image,
      # [ { run = { env; shell; mounts = [ { src; dst; } ]; script; }; } ]
      # or [ { copy = { srcs; dst; chmod ? null; excludes ? [ ]; }; } ]: srcs may be globs
      steps,
    }:
    let
      q = lib.escapeShellArg;
      run =
        r:
        let
          binds = r.mounts ++ [
            {
              src = "${aptConf}";
              dst = "/etc/apt/apt.conf.d/00cargo-green";
            }
          ];
        in
        ''
          # Mount points that don't exist get created: remember where, to remove them after
          stubs=()
          ${lib.concatMapStrings (m: ''
            p=${q m.dst}
            while [ ! -e "$out$p" ] && [ ! -e "$out$(dirname "$p")" ]; do p=$(dirname "$p"); done
            [ -e "$out$p" ] || stubs+=("$p")
          '') binds}
          bwrap \
            --bind $out / \
            --dev /dev --proc /proc \
            --unshare-all --uid 0 --gid 0 --hostname buildkitsandbox \
            --seccomp 9 \
            ${lib.concatMapStrings (m: "--ro-bind ${q m.src} ${q m.dst} ") binds} \
            --clearenv \
            ${lib.concatStrings (lib.mapAttrsToList (k: v: "--setenv ${q k} ${q v} ") r.env)} \
            --chdir / \
            ${lib.concatMapStringsSep " " q r.shell} ${q r.script} 9<${chownsSucceed}
          for p in "''${stubs[@]}"; do rm -rf "$out$p"; done
        '';
    in
    pkgs.runCommand name { nativeBuildInputs = [ pkgs.bubblewrap ]; } ''
      mkdir $out
      cp -a ${image}/. $out/
      chmod -R u+w $out
      umask 022
      ${lib.concatMapStrings (s: if s ? run then run s.run else copyInto s.copy) steps}
    '';

  # A stage FROM scratch of COPY --from=<stage FROM scratch>s, e.g. what merges `debs-<h>-<i>`s
  copies =
    { name, steps }:
    pkgs.runCommand name { } ''
      mkdir $out
      ${lib.concatMapStrings (s: copyInto s.copy) steps}
    '';

  # ADD --unpack --checksum=sha256:<hex> https://static.crates.io/crates/<name>/<name>-<version>.crate /
  crate =
    { url, sha256 }:
    pkgs.runCommand "crate" { } ''
      mkdir -p $out
      tar -xzf ${pkgs.fetchurl { inherit url sha256; }} -C $out
    '';

  # A RUN of a stage FROM a Rust base, with its WORKDIRs and mounts, keeping what COPYs take.
  # Either atop a whole `base` (its files bound read-only, but along the paths to mounts,
  # WORKDIRs and what gets COPYed), or with only a `rust` toolchain and Nix's C toolchain.
  run =
    {
      name,
      rust ? null, # the toolchain
      base ? null,
      env, # the base's ENVs
      workdirs, # in order: the last one is the RUN's
      adds ? [ ], # COPY [ { src; dst; } ] before the RUN: it may write there, the stage keeps them
      mounts, # [ { src; dst; rw ? false; } ]: what a RUN writes to an rw one is dropped after it
      script,
      copies, # COPY --parents [ { pivot; path; } ]: path is relative to pivot, may be a glob. Or COPY [ { src; } ]
    }:
    let
      cargoBin = pkgs.runCommand "cargo-bin" { } ''
        mkdir -p $out
        for f in ${rust}/bin/*; do
          ln -s "${env.RUSTUP_HOME}/toolchains/${env.RUSTUP_TOOLCHAIN}/bin/''${f##*/}" $out/
        done
      '';
      binds = lib.optionals (base == null) [
        {
          src = "${rust}";
          dst = "${env.RUSTUP_HOME}/toolchains/${env.RUSTUP_TOOLCHAIN}";
        }
        {
          src = "${cargoBin}";
          dst = "${env.CARGO_HOME}/bin";
        }
        {
          src = "${fhs}/usr/bin";
          dst = "/usr/bin";
        }
        {
          src = "${fhs}/usr/lib64";
          dst = "/usr/lib64";
        }
      ]
      ++ mounts;
      q = lib.escapeShellArg;
      along = map (m: m.dst) mounts ++ workdirs ++ map (a: a.dst) adds;
      root =
        if base == null then
          ''
            ln -s usr/bin $root/bin
            ln -s usr/lib64 $root/lib64
          ''
        else
          ''
            along=(${lib.concatMapStringsSep " " q along})
            leads() { for a in "''${along[@]}"; do case "$a/" in "$1"/*) return 0;; esac; done; return 1; }
            bindtree() {
              local e rel
              for e in ${base}$1/* ${base}$1/.[!.]*; do
                [ -e "$e" ] || [ -L "$e" ] || continue
                rel="$1/''${e##*/}"
                case "$rel" in /proc|/dev|/sys|/tmp) continue;; esac
                if [ -L "$e" ]; then ln -s "$(readlink "$e")" "$root$rel"
                elif [ -d "$e" ] && leads "$rel"; then mkdir -p "$root$rel"; bindtree "$rel"
                elif [ -d "$e" ]; then mkdir -p "$root$rel"; based+=(--ro-bind "$e" "$rel")
                else touch "$root$rel"; based+=(--ro-bind "$e" "$rel")
                fi
              done
            }
            bindtree ""
          '';
    in
    pkgs.runCommand name
      {
        nativeBuildInputs = [ pkgs.bubblewrap ];
        script = script;
        passAsFile = [ "script" ];
      }
      ''
        root=$PWD/root
        mkdir -p $root/tmp
        based=()
        ${root}
        ${lib.concatMapStrings (w: "mkdir -p $root${q w}\n") workdirs}
        ${lib.concatMapStrings (a: ''
          if [ -d ${q a.src} ]; then
            mkdir -p $root${q a.dst} && cp -r ${q a.src}/. $root${q a.dst}/
          else
            mkdir -p "$(dirname $root${q a.dst})" && cp ${q a.src} $root${q a.dst}
          fi
          chmod -R u+w $root${q a.dst}
        '') adds}
        ${lib.concatImapStrings (
          i: m:
          lib.optionalString (m.rw or false) "cp -r ${q m.src} $PWD/rw${toString i} && chmod -R u+w $PWD/rw${toString i}\n"
        ) binds}
        bwrap \
          --bind $root / \
          "''${based[@]}" \
          --ro-bind /nix/store /nix/store \
          --dev /dev --proc /proc --tmpfs /tmp \
          --unshare-all --uid 0 --gid 0 \
          --seccomp 9 \
          ${
            lib.concatImapStrings (
              i: m:
              if m.rw or false then
                "--bind $PWD/rw${toString i} ${q m.dst} "
              else
                "--ro-bind ${q m.src} ${q m.dst} "
            ) binds
          } \
          --ro-bind $scriptPath /.script \
          --clearenv \
          ${lib.concatStrings (lib.mapAttrsToList (k: v: "--setenv ${q k} ${q v} ") env)} \
          --setenv HOME /root \
          --chdir ${q (lib.last workdirs)} \
          /bin/sh -c 'exec /bin/sh -eux -c "$(cat /.script)"' 9<${chownsSucceed}
        rm $root/.script
        # Drop mount points: what they hid isn't the RUN's
        ${lib.concatMapStrings (m: ''
          d=$root${q m.dst}
          if [ -f "$d" ] && [ ! -s "$d" ]; then rm "$d"; elif [ -d "$d" ]; then rmdir "$d" 2>/dev/null || :; fi
        '') binds}
        mkdir $out
        shopt -s nullglob
        ${lib.concatMapStrings (
          c:
          if c ? pivot then
            "(cd $root${q c.pivot} && cp -a --parents ${c.path} $out/)\n"
          else
            "if [ -d $root${q c.src} ]; then cp -a $root${q c.src}/. $out/; else cp -a $root${q c.src} $out/; fi\n"
        ) copies}
      '';
}
