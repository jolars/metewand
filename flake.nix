{
  description = "Reproducible computational benchmarks across languages";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs =
    { nixpkgs, rust-overlay, ... }:
    let
      forAllSystems = nixpkgs.lib.genAttrs [
        "aarch64-darwin"
        "aarch64-linux"
        "x86_64-linux"
      ];

      manifest = (builtins.fromTOML (builtins.readFile ./Cargo.toml)).package;
      toolchain = (builtins.fromTOML (builtins.readFile ./rust-toolchain.toml)).toolchain;

      packages = forAllSystems (
        system:
        let
          pkgs = import nixpkgs {
            inherit system;
            overlays = [ rust-overlay.overlays.default ];
          };
          rust = pkgs.rust-bin.stable.${toolchain.channel}.minimal;
          rustPlatform = pkgs.makeRustPlatform {
            cargo = rust;
            rustc = rust;
          };

          metewand = rustPlatform.buildRustPackage {
            pname = manifest.name;
            inherit (manifest) version;
            src = ./.;
            cargoLock.lockFile = ./Cargo.lock;

            nativeBuildInputs = [ pkgs.installShellFiles ];

            # The full integration suite also exercises external worker environments.
            cargoTestFlags = [
              "--test"
              "integration"
            ];
            checkFlags = [
              "build_generates_shell_completions"
              "build_generates_manpages"
            ];

            postInstall = ''
              installShellCompletion --cmd metewand \
                --bash target/completions/metewand.bash \
                --fish target/completions/metewand.fish \
                --zsh target/completions/_metewand

              installManPage target/man/*.1
            '';

            meta = {
              inherit (manifest) description homepage;
              license = with pkgs.lib.licenses; [
                mit
                asl20
              ];
              mainProgram = manifest.name;
            };
          };
        in
        {
          inherit metewand;
          default = metewand;
        }
      );
    in
    {
      inherit packages;
      apps = forAllSystems (system: {
        default = {
          type = "app";
          program = nixpkgs.lib.getExe packages.${system}.metewand;
          meta.description = manifest.description;
        };
      });
    };
}
