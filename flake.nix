{
  description = "Minimal agent using Nix as the default shell execution environment";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
  };

  outputs = {
    self,
    nixpkgs,
  }: let
    systems = [
      "x86_64-linux"
      "aarch64-linux"
      "x86_64-darwin"
      "aarch64-darwin"
    ];
    forAllSystems = f: nixpkgs.lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});
  in {
    packages = forAllSystems (
      pkgs: let
        mna = pkgs.rustPlatform.buildRustPackage {
          pname = "mna";
          version = "0.1.0";
          src = ./.;

          cargoLock = {
            lockFile = ./Cargo.lock;
          };

          nativeCheckInputs = [pkgs.git];

          postInstall = ''
            ln -s mna $out/bin/mna-submit
            ln -s mna $out/bin/mna-tools
            ln -s mna $out/bin/mna-env
          '';

          meta = with pkgs.lib; {
            description = "Minimal agent using Nix as the default shell execution environment";
            mainProgram = "mna";
            license = licenses.mit;
            platforms = systems;
          };
        };
      in {
        inherit mna;
        default = mna;
      }
    );

    apps = forAllSystems (pkgs: {
      default = {
        type = "app";
        program = "${self.packages.${pkgs.stdenv.hostPlatform.system}.default}/bin/mna";
      };
    });

    devShells = forAllSystems (pkgs: {
      default = pkgs.mkShell {
        packages = [
          pkgs.rustc
          pkgs.cargo
          pkgs.clippy
          pkgs.rustfmt
          pkgs.git
          pkgs.jq
        ];
      };
    });

    checks = forAllSystems (pkgs: {
      default = self.packages.${pkgs.stdenv.hostPlatform.system}.default;
    });
  };
}
