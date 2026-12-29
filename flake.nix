{
  description = "RSS reader for the terminal";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/23bf3288d87fd6d46b0f2ef6e7050b770839f5d6";
  };

  outputs =
    { self, nixpkgs }:
    let
      systems = [
        "x86_64-linux"
        "aarch64-darwin"
      ];
      forAllSystems = f: nixpkgs.lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});
      cargoToml = builtins.fromTOML (builtins.readFile ./Cargo.toml);
      # Match CI debug info settings for dev/test builds.
      cargoCheckEnv = {
        CARGO_PROFILE_DEV_DEBUG = "0";
        CARGO_PROFILE_TEST_DEBUG = "0";
      };
      # cargoSetupHook sets LIBSQLITE3_SYS_USE_PKG_CONFIG=1, overriding bundled rusqlite.
      commonNativeBuildInputs = pkgs: [ pkgs.pkg-config ];
      commonBuildInputs =
        pkgs: [ pkgs.sqlite ] ++ pkgs.lib.optionals pkgs.stdenv.hostPlatform.isLinux [ pkgs.openssl ];
    in
    {
      packages = forAllSystems (
        pkgs:
        let
          inherit (pkgs) lib;
          storyship = pkgs.rustPlatform.buildRustPackage {
            pname = cargoToml.package.name;
            version = cargoToml.package.version;
            src = self;

            cargoLock.lockFile = ./Cargo.lock;

            nativeBuildInputs = commonNativeBuildInputs pkgs;
            buildInputs = commonBuildInputs pkgs;

            # Tests run once in checks.tests instead of inside packages.storyship.
            doCheck = false;

            meta = {
              description = cargoToml.package.description;
              homepage = cargoToml.package.repository;
              license = with lib.licenses; [
                mit
                asl20
              ];
              mainProgram = "storyship";
            };
          };
        in
        {
          inherit storyship;
          default = storyship;
        }
      );

      devShells = forAllSystems (pkgs: {
        default = pkgs.mkShell {
          packages = [
            pkgs.cargo
            pkgs.rustc
            pkgs.clippy
            pkgs.rustfmt
            pkgs.nixfmt
          ]
          ++ commonNativeBuildInputs pkgs
          ++ commonBuildInputs pkgs;
        };
      });

      formatter = forAllSystems (pkgs: pkgs.nixfmt);

      checks = forAllSystems (
        pkgs:
        let
          storyship = self.packages.${pkgs.stdenv.hostPlatform.system}.storyship;
          mkCargoCheck =
            name: args:
            pkgs.stdenv.mkDerivation (
              cargoCheckEnv
              // {
                inherit name;
                src = self;
                cargoDeps = storyship.cargoDeps;
                nativeBuildInputs = [
                  pkgs.cargo
                  pkgs.rustc
                  pkgs.rustPlatform.cargoSetupHook
                ]
                ++ commonNativeBuildInputs pkgs
                ++ (args.nativeBuildInputs or [ ]);
                buildInputs = commonBuildInputs pkgs;
                dontInstall = true;
                buildPhase = ''
                  runHook preBuild
                  ${args.buildScript}
                  mkdir -p "$out"
                  runHook postBuild
                '';
              }
            );
        in
        {
          build = storyship;

          tests = mkCargoCheck "storyship-tests" {
            buildScript = ''
              tmp_env="$(mktemp -d)"
              trap 'rm -rf "$tmp_env"' EXIT
              mkdir -p "$tmp_env/home" "$tmp_env/data" "$tmp_env/config"
              HOME="$tmp_env/home" \
                XDG_DATA_HOME="$tmp_env/data" \
                XDG_CONFIG_HOME="$tmp_env/config" \
                cargo test --offline --frozen
            '';
          };

          # Omit -D warnings until the 2 pre-existing warnings in src/lib/channel.rs are addressed.
          clippy = mkCargoCheck "storyship-clippy" {
            nativeBuildInputs = [ pkgs.clippy ];
            buildScript = ''
              cargo clippy --offline --frozen --all-targets
            '';
          };

          fmt = pkgs.stdenv.mkDerivation {
            name = "storyship-fmt";
            src = self;
            nativeBuildInputs = [
              pkgs.cargo
              pkgs.rustfmt
              pkgs.nixfmt
            ];
            dontConfigure = true;
            dontInstall = true;
            buildPhase = ''
              runHook preBuild
              cargo fmt --check
              nixfmt --check flake.nix
              mkdir -p "$out"
              runHook postBuild
            '';
          };
        }
      );
    };
}
