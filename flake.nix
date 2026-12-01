{
  description = "Boring Ahh ROM Player";

  inputs = {
    nixpkgs.url = "https://channels.nixos.org/nixos-unstable/nixexprs.tar.zst";
    crane.url = "github:ipetkov/crane";
  };

  outputs =
    {
      self,
      nixpkgs,
      crane,
    }:
    let
      systems = [
        "x86_64-linux"
        "aarch64-linux"
      ];
      forAllSystems = nixpkgs.lib.genAttrs systems;
      cargoPackage = (builtins.fromTOML (builtins.readFile ./Cargo.toml)).package;
      mkBuildContext =
        system:
        let
          pkgs = nixpkgs.legacyPackages.${system};
          craneLib = crane.mkLib pkgs;
          cargoSrc = craneLib.cleanCargoSource ./.;
          src = pkgs.lib.cleanSourceWith {
            src = ./.;
            filter =
              path: _type:
              let
                base = baseNameOf path;
              in
              !(builtins.elem base [
                "target"
                "result"
                "saves"
                "roms"
                "secrets"
                ".direnv"
              ]);
          };
          commonArgs = {
            pname = cargoPackage.name;
            version = cargoPackage.version;
            strictDeps = true;
          };
          cargoArtifacts = craneLib.buildDepsOnly (
            commonArgs
            // {
              src = cargoSrc;
            }
          );
        in
        {
          inherit
            pkgs
            craneLib
            cargoSrc
            src
            commonArgs
            cargoArtifacts
            ;
        };
    in
    {
      packages = forAllSystems (
        system:
        let
          inherit (mkBuildContext system)
            pkgs
            craneLib
            src
            commonArgs
            cargoArtifacts
            ;

          barp = craneLib.buildPackage (
            commonArgs
            // {
              inherit cargoArtifacts;
              inherit src;
              meta = {
                description = "Boring Ahh ROM Player";
                mainProgram = "barp";
              };
            }
          );

          emulatorjs = pkgs.callPackage ./nix/emulatorjs.nix { };

          barp-docker = pkgs.callPackage ./nix/docker.nix {
            inherit barp emulatorjs;
          };
        in
        {
          inherit barp emulatorjs barp-docker;
          default = barp;
        }
      );

      # Boots a homebrew ROM for every built-in system in headless Chromium.
      # Needs network access to download the test ROMs (cached afterwards).
      #   nix run .#system-tests                  # all systems
      #   nix run .#system-tests -- gba snes      # a subset
      #   nix run .#system-tests -- --headed nes  # watch it run
      apps = forAllSystems (
        system:
        let
          pkgs = nixpkgs.legacyPackages.${system};
          inherit (self.packages.${system}) barp emulatorjs;
          python = pkgs.python3.withPackages (ps: [
            ps.pillow
            ps.playwright
          ]);
          runner = pkgs.writeShellApplication {
            name = "barp-system-tests";
            text = ''
              export PLAYWRIGHT_BROWSERS_PATH=${pkgs.playwright-driver.browsers}
              export PLAYWRIGHT_SKIP_VALIDATE_HOST_REQUIREMENTS=true
              exec ${python}/bin/python3 ${./tests/systems}/run.py \
                --barp ${barp}/bin/barp \
                --emulatorjs ${emulatorjs} \
                "$@"
            '';
          };
        in
        {
          system-tests = {
            type = "app";
            program = "${runner}/bin/barp-system-tests";
          };
        }
      );

      overlays.default = final: _prev: {
        barp = self.packages.${final.stdenv.hostPlatform.system}.barp;
        barp-emulatorjs = self.packages.${final.stdenv.hostPlatform.system}.emulatorjs;
      };

      nixosModules.default = {
        imports = [ ./nix/module.nix ];
        nixpkgs.overlays = [ self.overlays.default ];
      };
      checks = forAllSystems (
        system:
        let
          inherit (mkBuildContext system)
            craneLib
            cargoSrc
            src
            commonArgs
            cargoArtifacts
            ;
        in
        {
          # Clippy needs frontend/ for rust-embed, but still reuses cargoArtifacts.
          clippy = craneLib.cargoClippy (
            commonArgs
            // {
              inherit src cargoArtifacts;
              cargoClippyExtraArgs = "--all-targets -- --deny warnings";
            }
          );
          # Unit tests, plus a check that every built-in system's core ships
          # in the EmulatorJS build we package.
          test = craneLib.cargoTest (
            commonArgs
            // {
              inherit src cargoArtifacts;
              BARP_EMULATORJS_PATH = self.packages.${system}.emulatorjs;
            }
          );
          fmt = craneLib.cargoFmt {
            src = cargoSrc;
          };
        }
      );

      devShells = forAllSystems (
        system:
        let
          pkgs = nixpkgs.legacyPackages.${system};
        in
        {
          default = pkgs.mkShell {
            packages = [
              pkgs.cargo
              pkgs.curl
              pkgs.p7zip
              pkgs.python3
              pkgs.rustc
              pkgs.rustfmt
              pkgs.clippy
              pkgs.unzip
            ];
          };
        }
      );
    };
}
