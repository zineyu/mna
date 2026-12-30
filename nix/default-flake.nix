{
  description = "Dedicated Nix flake shell for mini-nix-agent";

  inputs = {
    nixpkgs.url = "nixpkgs";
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
      devShells = forAllSystems (pkgs: {
        default = pkgs.mkShellNoCC {
          packages = with pkgs; [
            bash
            coreutils
            findutils
            gnugrep
            gnused
            diffutils
            patch
            git
            ripgrep
            fd
            jq
            python3
          ];

          env = {
            PAGER = "cat";
            GIT_PAGER = "cat";
            MANPAGER = "cat";
            LESS = "-R";
            PIP_NO_INPUT = "1";
            CI = "true";
          };

          shellHook = ''
          '';
        };
      });
    };
}
