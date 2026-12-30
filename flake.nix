{
  description = "Minimal SWE agent using Nix as the default shell execution environment";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
  };

  outputs = { self, nixpkgs }:
    let
      systems = [
        "x86_64-linux"
        "aarch64-linux"
        "x86_64-darwin"
        "aarch64-darwin"
      ];
      forAllSystems = f: nixpkgs.lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});
    in
    {
      packages = forAllSystems (pkgs:
        let
          mini-nix-agent = pkgs.rustPlatform.buildRustPackage {
            pname = "mini-nix-agent";
            version = "0.1.0";
            src = ./.;

            cargoLock = {
              lockFile = ./Cargo.lock;
            };

            nativeCheckInputs = [ pkgs.git ];

            postInstall = ''
              ln -s mini-nix-agent $out/bin/mna
            '';

            meta = with pkgs.lib; {
              description = "Minimal SWE agent using Nix as the default shell execution environment";
              mainProgram = "mini-nix-agent";
              license = licenses.mit;
              platforms = systems;
            };
          };
        in
        {
          inherit mini-nix-agent;
          default = mini-nix-agent;
        }
      );

      apps = forAllSystems (pkgs: {
        default = {
          type = "app";
          program = "${self.packages.${pkgs.stdenv.hostPlatform.system}.default}/bin/mini-nix-agent";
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
