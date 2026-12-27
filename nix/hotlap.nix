{
  pkgs,
  crane,
  src ? ../.,
  withRuntimeTools ? false,
}:
let
  craneLib = crane.mkLib pkgs;
  packageDescription = "hotlap CLI";
  runtimeTools = pkgs.lib.optionals pkgs.stdenv.hostPlatform.isLinux (
    with pkgs; [
      perf
      heaptrack
      strace
      bpftrace
    ]
  );
  commonArgs = {
    src = pkgs.lib.cleanSourceWith {
      src = pkgs.lib.cleanSource src;
      filter =
        path: type:
        craneLib.filterCargoSources path type
        || pkgs.lib.any (suffix: pkgs.lib.hasSuffix suffix (toString path)) [
          "/vendor/inferno/src/flamegraph/flamegraph.css"
          "/vendor/inferno/src/flamegraph/flamegraph.js"
          "/LICENSE-APACHE"
          "/LICENSE-MIT"
          "/vendor/inferno/LICENSE"
        ];
    };
    strictDeps = true;
  };
  cargoArtifacts = craneLib.buildDepsOnly (
    commonArgs
    // {
      pname = "hotlap";
      version = "0.2.0";
      cargoExtraArgs = "--bins";
      doCheck = false;
    }
  );
in
craneLib.buildPackage (
  commonArgs
  // {
    pname = "hotlap";
    version = "0.2.0";
    inherit cargoArtifacts;
    cargoExtraArgs = "--bins";
    doCheck = false;
    nativeBuildInputs = pkgs.lib.optionals withRuntimeTools [ pkgs.makeWrapper ];
    postInstall = ''
      mkdir -p "$out/share/doc/hotlap/vendor/addr2line" "$out/share/doc/hotlap/vendor/inferno"
      install -m644 LICENSE-APACHE LICENSE-MIT "$out/share/doc/hotlap/"
      install -m644 vendor/addr2line/LICENSE-APACHE vendor/addr2line/LICENSE-MIT \
        "$out/share/doc/hotlap/vendor/addr2line/"
      install -m644 vendor/inferno/LICENSE "$out/share/doc/hotlap/vendor/inferno/"
    ''
    + pkgs.lib.optionalString (withRuntimeTools && pkgs.stdenv.hostPlatform.isDarwin) ''
      mkdir -p "$out/libexec"
      cat > "$out/libexec/xctrace" <<'EOF'
      #!/bin/sh
      export DEVELOPER_DIR=$(/usr/bin/env -u DEVELOPER_DIR /usr/bin/xcode-select -p)
      exec /usr/bin/xcrun xctrace "$@"
      EOF
      chmod +x "$out/libexec/xctrace"
    '';
    postFixup = pkgs.lib.optionalString withRuntimeTools ''
      for executable in hotlap cargo-hotlap; do
        wrapProgram "$out/bin/$executable" \
          --${if pkgs.stdenv.hostPlatform.isDarwin then "prefix" else "suffix"} PATH : "${
            if pkgs.stdenv.hostPlatform.isDarwin
            then "$out/libexec"
            else pkgs.lib.makeBinPath runtimeTools
          }"
      done
    '';
    meta = {
      description = packageDescription;
      mainProgram = "hotlap";
      platforms = pkgs.lib.platforms.linux ++ pkgs.lib.platforms.darwin;
      license = with pkgs.lib.licenses; [
        asl20
        mit
      ];
    };
  }
)
