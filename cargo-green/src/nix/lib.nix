# cargo-green's Nix runner: builds what a Containerfile's stages would, at the same guest paths.
{ nixpkgs }:
let
  pkgs = import nixpkgs { };
  inherit (pkgs) lib;

  # Official Rust distributions, as rustup installs them: same rustc, same std, same outputs.
  manifestUrl =
    channel:
    let
      m = builtins.match "(nightly|beta)-([0-9]{4}-[0-9]{2}-[0-9]{2})" channel;
    in
    if m != null then
      "https://static.rust-lang.org/dist/${builtins.elemAt m 1}/channel-rust-${builtins.elemAt m 0}.toml"
    else
      "https://static.rust-lang.org/dist/channel-rust-${channel}.toml";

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
  toolchain =
    {
      name, # e.g. 1.94.0-x86_64-unknown-linux-gnu
      channel, # e.g. 1.94.0
      host,
      targets ? [ ],
      components ? [ ],
    }:
    let
      manifest = builtins.fromTOML (builtins.readFile (builtins.fetchurl (manifestUrl channel)));
      renamed = c: manifest.renames.${c}.to or c;
      pkgOf =
        c: target:
        let
          p = manifest.pkg.${renamed c}.target;
        in
        p.${target} or p."*";
      wanted =
        [
          (pkgOf "rustc" host)
          (pkgOf "cargo" host)
          (pkgOf "rust-std" host)
        ]
        ++ map (pkgOf "rust-std") targets
        ++ map (c: pkgOf c host) components;
      srcs = map (
        p:
        pkgs.fetchurl {
          url = p.xz_url;
          sha256 = p.xz_hash;
        }
      ) wanted;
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
        for src in ${lib.concatStringsSep " " srcs}; do
          tar -xJf "$src"
          for dir in */; do
            for comp in $(cat "$dir/components"); do cp -a "$dir/$comp/." $out/; done
            rm -rf "$dir"
          done
        done
        autoPatchelf $(find $out -type f \( -perm -u+x -o -name '*.so*' \) -not -path "$out/lib/rustlib/*/lib/*")
      '';

  # ADD --unpack --checksum=sha256:<hex> https://static.crates.io/crates/<name>/<name>-<version>.crate /
  crate =
    { url, sha256 }:
    pkgs.runCommand "crate" { } ''
      mkdir -p $out
      tar -xzf ${pkgs.fetchurl { inherit url sha256; }} -C $out
    '';

  # A RUN of a stage FROM a Rust base, with its WORKDIRs and mounts, keeping what COPYs take.
  run =
    {
      name,
      rust, # the toolchain
      env, # the base's ENVs
      workdirs, # in order: the last one is the RUN's
      mounts, # [ { src; dst; } ]
      script,
      copies, # COPY --parents [ { pivot; path; } ]: path is relative to pivot, may be a glob
    }:
    let
      cargoBin = pkgs.runCommand "cargo-bin" { } ''
        mkdir -p $out
        for f in ${rust}/bin/*; do
          ln -s "${env.RUSTUP_HOME}/toolchains/${env.RUSTUP_TOOLCHAIN}/bin/''${f##*/}" $out/
        done
      '';
      binds = [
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
        ln -s usr/bin $root/bin
        ln -s usr/lib64 $root/lib64
        ${lib.concatMapStrings (w: "mkdir -p $root${q w}\n") workdirs}
        bwrap \
          --bind $root / \
          --ro-bind /nix/store /nix/store \
          --dev /dev --proc /proc --tmpfs /tmp \
          --unshare-all --uid 0 --gid 0 \
          ${lib.concatMapStrings (m: "--ro-bind ${q m.src} ${q m.dst} ") binds} \
          --ro-bind $scriptPath /.script \
          --clearenv \
          ${lib.concatStrings (lib.mapAttrsToList (k: v: "--setenv ${q k} ${q v} ") env)} \
          --setenv HOME /root \
          --chdir ${q (lib.last workdirs)} \
          /bin/sh -c 'exec /bin/sh -eux -c "$(cat /.script)"'
        rm $root/.script
        # Drop mount points: what they hid isn't the RUN's
        ${lib.concatMapStrings (m: ''
          d=$root${q m.dst}
          if [ -f "$d" ] && [ ! -s "$d" ]; then rm "$d"; elif [ -d "$d" ]; then rmdir "$d" 2>/dev/null || :; fi
        '') binds}
        mkdir $out
        shopt -s nullglob
        ${lib.concatMapStrings (c: "(cd $root${q c.pivot} && cp -a --parents ${c.path} $out/)\n") copies}
      '';
}
