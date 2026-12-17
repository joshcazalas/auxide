{
  description = "Auxide Discord music bot";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    flake-parts.url = "github:hercules-ci/flake-parts";
  };

  outputs =
    inputs@{
      self,
      flake-parts,
      ...
    }:
    flake-parts.lib.mkFlake { inherit inputs; } {
      systems = [ "x86_64-linux" ];

      flake.nixosModules.default = import ./nix/module.nix self;

      perSystem =
        { pkgs, ... }:
        let
          # One nixpkgs package supplies the yt-dlp plugin and its HTTP server.
          pot-provider = pkgs.python3Packages.bgutil-ytdlp-pot-provider;
          yt-dlp-with-pot = pkgs.python3.withPackages (ps: [
            ps.yt-dlp
            pot-provider
          ]);

          runtimePath = pkgs.lib.makeBinPath [
            pkgs.deno
            pkgs.ffmpeg-headless
            yt-dlp-with-pot
          ];

          # Pure flake evaluations see the development version. Only the release
          # builder supplies the tag version, which becomes a derivation input.
          releaseVersion = builtins.getEnv "AUXIDE_RELEASE_VERSION";
          version =
            if releaseVersion == "" then
              (builtins.fromTOML (builtins.readFile ./Cargo.toml)).package.version
            else
              releaseVersion;
          auxide = pkgs.rustPlatform.buildRustPackage {
            pname = "auxide";
            inherit version;
            env.AUXIDE_RELEASE_VERSION = version;
            # Cargo builds the binary here. The Rust job runs the tests from
            # the full checkout, including integration fixtures and mocks.
            src = pkgs.lib.fileset.toSource {
              root = ./.;
              fileset = pkgs.lib.fileset.unions [
                ./Cargo.toml
                ./Cargo.lock
                (pkgs.lib.fileset.difference ./src (
                  pkgs.lib.fileset.unions [
                    ./src/audio/http/tests.rs
                    ./src/discord/playback/tests.rs
                    ./src/fake_discord.rs
                    ./src/gateway_tests.rs
                    ./src/gateway_tests
                    ./src/player/tests.rs
                  ]
                ))
              ];
            };
            cargoLock.lockFile = ./Cargo.lock;

            # scripts/check.sh runs the tests separately in CI.
            doCheck = false;

            nativeBuildInputs = [
              pkgs.makeWrapper
              pkgs.pkg-config
            ];
            buildInputs = [
              pkgs.libopus
              pkgs.openssl
            ];

            postInstall = ''
              wrapProgram "$out/bin/auxide" \
                --prefix PATH : ${runtimePath}
            '';

            meta = {
              description = "Self-hosted Discord music bot with encrypted voice";
              homepage = "https://github.com/joshcazalas/auxide";
              license = pkgs.lib.licenses.mit;
              mainProgram = "auxide";
              platforms = [ "x86_64-linux" ];
            };
          };

          enabledModule = inputs.nixpkgs.lib.nixosSystem {
            system = pkgs.stdenv.hostPlatform.system;
            modules = [
              self.nixosModules.default
              {
                services.auxide.enable = true;
                system.stateVersion = "26.05";
              }
            ];
          };

          services = enabledModule.config.systemd.services;
          providerUnit = services.auxide-pot-provider;
          externalProvider = enabledModule.extendModules {
            modules = [ { services.auxide.poTokenProvider.enable = false; } ];
          };

          module-evaluation =
            assert services.auxide.serviceConfig.User == "auxide";
            assert services.auxide.serviceConfig.Group == "auxide";
            assert
              services.auxide.serviceConfig.LoadCredentialEncrypted == [
                "discord-token:/var/lib/auxide/discord-token"
              ];
            assert
              providerUnit.serviceConfig.ExecStart
              == "${pkgs.lib.getExe pot-provider} --host 127.0.0.1 --port 4416";
            assert providerUnit.serviceConfig.RestartSec == "5s";
            assert providerUnit.startLimitBurst == 10;
            assert providerUnit.startLimitIntervalSec == 120;
            assert builtins.elem "auxide-pot-provider.service" services.auxide.wants;
            assert builtins.elem "auxide-pot-provider.service" services.auxide.after;
            assert !(externalProvider.config.systemd.services ? auxide-pot-provider);
            assert
              !(builtins.elem "auxide-pot-provider.service" externalProvider.config.systemd.services.auxide.wants);
            pkgs.runCommand "auxide-nixos-module-evaluation" { } "touch $out";

          credential-helper = pkgs.lib.makeOverridable (
            {
              credentialFile ? "/var/lib/auxide/discord-token",
            }:
            pkgs.writeShellApplication {
              name = "auxide-credential";
              runtimeEnv.AUXIDE_CREDENTIAL_FILE = credentialFile;
              runtimeInputs = [
                pkgs.coreutils
                pkgs.systemd
              ];
              text = builtins.readFile ./nix/auxide-credential.sh;
            }
          ) { };

          oci-image = pkgs.dockerTools.buildLayeredImage {
            name = "ghcr.io/joshcazalas/auxide";
            tag = "v${version}";
            contents = [
              auxide
              pkgs.cacert
            ];
            extraCommands = ''
              # Give Compose stable paths to the bundled provider and its
              # Node runtime without exposing version-specific store paths.
              mkdir -p bin tmp run/auxide
              ln -s ${pkgs.lib.getExe pot-provider} bin/bgutil-ytdlp-pot-provider
              ln -s ${pkgs.lib.getExe pkgs.nodejs} bin/node
              chmod 1777 tmp
              chmod 0755 run run/auxide
            '';
            config = {
              Entrypoint = [ "${auxide}/bin/auxide" ];
              Cmd = [
                "--config"
                "/run/auxide/config.toml"
                "run"
              ];
              Env = [ "SSL_CERT_FILE=${pkgs.cacert}/etc/ssl/certs/ca-bundle.crt" ];
              User = "65532:65532";
              WorkingDir = "/";
            };
          };

          nixos-service = import ./nix/tests/service.nix {
            inherit pkgs;
            module = self.nixosModules.default;
          };

          release-helpers =
            pkgs.runCommand "auxide-release-helper-tests"
              {
                nativeBuildInputs = [
                  pkgs.bash
                  pkgs.coreutils
                  pkgs.findutils
                  pkgs.git
                  pkgs.jq
                  pkgs.python3
                ];
              }
              ''
                python3 ${./nix/tests/release-helpers.py} \
                  ${./scripts/build-release-artifacts.sh} ${./scripts/stage-release.sh} \
                  ${./scripts/release-base.sh} ${./compose.yaml} ${./config.example.toml}
                touch "$out"
              '';
        in
        {
          packages = {
            default = auxide;
            inherit
              credential-helper
              auxide
              oci-image
              pot-provider
              ;
          };

          checks = {
            inherit
              credential-helper
              auxide
              module-evaluation
              oci-image
              nixos-service
              release-helpers
              ;
          };

          devShells = {
            default = pkgs.mkShell {
              packages = [
                pkgs.cargo
                pkgs.clippy
                pkgs.gitleaks
                pkgs.actionlint
                pkgs.deadnix
                pkgs.deno
                pkgs.ffmpeg-headless
                pkgs.libopus
                pkgs.openssl
                pkgs.pkg-config
                pkgs.rustc
                pkgs.rustfmt
                pkgs.shellcheck
                pkgs.statix
                # The same yt-dlp the bot runs, plugin and all. Without it the
                # source probe cannot ask for a proof-of-origin token, so it would
                # be checking a configuration nothing ships.
                yt-dlp-with-pot
              ];

              RUST_BACKTRACE = "1";
            };

            release = pkgs.mkShell {
              packages = [
                pkgs.gh
                pkgs.jq
                pkgs.sbomnix
                pkgs.skopeo
              ];
            };

            container-test = pkgs.mkShell {
              packages = [
                pkgs.docker-client
                pkgs.jq
                pkgs.skopeo
              ];
            };
          };

          formatter = pkgs.nixfmt-tree;
        };
    };
}
