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
              "shell_completions_use_the_command_tree"
              "manpage_generation_publishes_all_pages"
            ];

            postInstall = ''
              "$out/bin/metewand" generate completions bash > metewand.bash
              "$out/bin/metewand" generate completions fish > metewand.fish
              "$out/bin/metewand" generate completions zsh > _metewand
              installShellCompletion --cmd metewand \
                --bash metewand.bash \
                --fish metewand.fish \
                --zsh _metewand

              "$out/bin/metewand" generate manpages --output-dir man
              installManPage man/*.1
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
