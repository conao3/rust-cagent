{
  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
    flake-parts.url = "github:hercules-ci/flake-parts";
    treefmt-nix = {
      url = "github:numtide/treefmt-nix";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs =
    inputs:
    inputs.flake-parts.lib.mkFlake { inherit inputs; } {
      systems = [
        "x86_64-linux"
        "aarch64-darwin"
      ];

      imports = [
        inputs.treefmt-nix.flakeModule
      ];

      perSystem =
        {
          pkgs,
          ...
        }:
        let
          cargoToml = builtins.fromTOML (builtins.readFile ./Cargo.toml);
          cagent = pkgs.rustPlatform.buildRustPackage {
            pname = cargoToml.package.name;
            inherit (cargoToml.package) version;
            src = pkgs.lib.cleanSource ./.;
            cargoLock.lockFile = ./Cargo.lock;
            nativeBuildInputs = [ pkgs.pkg-config ];
            meta = {
              inherit (cargoToml.package) description;
              homepage = cargoToml.package.repository;
              license = pkgs.lib.licenses.asl20;
              mainProgram = "cagent";
            };
          };
        in
        {
          packages = {
            default = cagent;
            inherit cagent;
          };

          checks = {
            build = cagent;
            # Builds the proofs and checks that the committed test vectors are up to date.
            proofs =
              pkgs.runCommand "cagent-proofs"
                {
                  src = pkgs.lib.cleanSource ./proofs;
                  nativeBuildInputs = [ pkgs.lean4 ];
                }
                ''
                  cp -r --no-preserve=mode "$src" proofs
                  cd proofs
                  export HOME="$TMPDIR"
                  lake build --wfail
                  lake env lean --run Vectors.lean | diff vectors.json -
                  touch "$out"
                '';
          };

          treefmt = {
            programs.nixfmt.enable = true;
            programs.rustfmt.enable = true;
          };

          devShells.default = pkgs.mkShell {
            packages = with pkgs; [
              # Listed before rustup, whose rust-analyzer proxy needs an extra component.
              rust-analyzer
              # Provides the toolchain that rust-toolchain.toml pins, as in CI.
              rustup
              lean4
            ];
          };
        };
    };
}
