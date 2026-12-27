{
  description = "hotlap CLI";

  inputs = {
    crane.url = "github:ipetkov/crane";
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
  };

  outputs =
    {
      self,
      crane,
      nixpkgs,
      ...
    }:
    let
      packageDescription = "hotlap CLI";
      systems = [
        "aarch64-darwin"
        "aarch64-linux"
        "x86_64-darwin"
        "x86_64-linux"
      ];

      forAllSystems =
        f:
        nixpkgs.lib.genAttrs systems (
          system:
          f {
            inherit system;
            pkgs = import nixpkgs { inherit system; };
          }
        );
    in
    {
      packages = forAllSystems (
        { pkgs, ... }:
        {
          default = import ./nix/hotlap.nix { inherit pkgs crane; };
          hotlap-wrapped = import ./nix/hotlap.nix {
            inherit pkgs crane;
            withRuntimeTools = true;
          };
        }
        // pkgs.lib.optionalAttrs (pkgs.stdenv.hostPlatform.isLinux || pkgs.stdenv.hostPlatform.isDarwin) {
          hotlap-addr2line = pkgs.callPackage ./nix/binutils-provider.nix { };
        }
      );

      checks = forAllSystems (
        { pkgs, system }:
        let
          callPackageHotlap = pkgs.callPackage ./nix/hotlap.nix {
            inherit crane;
            src = ./.;
          };
        in
        {
          package-callpackage-interface =
            assert callPackageHotlap.drvPath == self.packages.${system}.default.drvPath;
            pkgs.runCommand "hotlap-callpackage-interface" { } ''
              mkdir "$out"
            '';
          package-source-assets = pkgs.runCommand "hotlap-package-source-assets" { } ''
            test -s ${self.packages.${system}.default.src}/vendor/inferno/src/flamegraph/flamegraph.css
            test -s ${self.packages.${system}.default.src}/vendor/inferno/src/flamegraph/flamegraph.js
            for file in LICENSE-APACHE LICENSE-MIT vendor/addr2line/LICENSE-APACHE vendor/addr2line/LICENSE-MIT vendor/inferno/LICENSE; do
              test -s ${self.packages.${system}.default.src}/"$file"
            done
            mkdir "$out"
          '';
          package-license-files = pkgs.runCommand "hotlap-package-license-files" { } ''
            for file in LICENSE-APACHE LICENSE-MIT vendor/addr2line/LICENSE-APACHE vendor/addr2line/LICENSE-MIT vendor/inferno/LICENSE; do
              cmp ${self.packages.${system}.default.src}/"$file" \
                ${self.packages.${system}.default}/share/doc/hotlap/"$file"
            done
            mkdir "$out"
          '';
        }
      );

      apps = forAllSystems (
        { system, ... }:
        {
          default = {
            type = "app";
            program = "${self.packages.${system}.default}/bin/hotlap";
            meta.description = packageDescription;
          };
          hotlap = {
            type = "app";
            program = "${self.packages.${system}.default}/bin/hotlap";
            meta.description = packageDescription;
          };
        }
      );

    };
}
