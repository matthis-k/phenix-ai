{
  description = "Phenix graph, storage, plugin, and kernel foundation";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/e7a3ca8092b61ff85b6a45bf863ea2b2d6a661b3";
  inputs.phenix-flake-ci.url = "github:matthis-k/phenix-flake-ci/e43cbfac0dd1c81644721904b88c78f4b155cca5";

  outputs =
    {
      self,
      nixpkgs,
      phenix-flake-ci,
      ...
    }:
    let
      system = "x86_64-linux";
      pkgs = import nixpkgs { inherit system; };
      inherit (pkgs) lib;
      workspace = builtins.fromTOML (builtins.readFile ./Cargo.toml);
      members = workspace.workspace.members;
      manifests = lib.genAttrs members (
        path: builtins.fromTOML (builtins.readFile (./. + "/${path}/Cargo.toml"))
      );
      memberFor =
        name:
        lib.findFirst (
          path: manifests.${path}.package.name == name
        ) (throw "Missing Cargo package ${name}") members;
      # Include dev/build dependencies too: semantic tests and examples need both.
      closure =
        roots:
        map (item: item.key) (
          builtins.genericClosure {
            startSet = map (key: { inherit key; }) roots;
            operator =
              { key }:
              map (key: { inherit key; }) (
                lib.concatMap
                  (
                    kind:
                    lib.concatMap (
                      dep:
                      lib.optional (builtins.isAttrs dep && dep ? path) (
                        lib.removePrefix (toString ./. + "/") (toString (./. + "/${key}/${dep.path}"))
                      )
                    ) (builtins.attrValues (manifests.${key}.${kind} or { }))
                  )
                  [
                    "dependencies"
                    "dev-dependencies"
                    "build-dependencies"
                  ]
              );
          }
        );
      sourceFor =
        paths:
        lib.cleanSourceWith {
          src = lib.fileset.toSource {
            root = ./.;
            fileset = lib.fileset.unions ([ ./Cargo.lock ] ++ map (path: ./. + "/${path}") paths);
          };
          filter =
            path: type:
            !(lib.elem (baseNameOf path) [
              "target"
              ".git"
            ]);
        };
      cargoDeps = pkgs.rustPlatform.importCargoLock {
        lockFile = ./Cargo.lock;
        allowBuiltinFetchGit = true;
      };
      mkRust =
        {
          name,
          packages,
          command,
          release ? false,
          installPhase ? "mkdir -p $out; touch $out/passed",
        }:
        let
          paths = closure (map memberFor packages);
          hasCurl = lib.any (path: lib.elem path paths) [
            "packages/phenix-provider-sse"
            "packages/phenix-credentials"
          ];
          manifest = (pkgs.formats.toml { }).generate "Cargo.toml" (
            workspace
            // {
              workspace = workspace.workspace // {
                members = paths;
              };
            }
          );
        in
        pkgs.rustPlatform.buildRustPackage {
          pname = "phenix-${name}";
          version = "0.1.0";
          src = sourceFor paths;
          inherit cargoDeps installPhase;
          postUnpack = ''cp ${manifest} "$sourceRoot/Cargo.toml"'';
          nativeBuildInputs = [ pkgs.clippy ] ++ lib.optional hasCurl pkgs.pkg-config;
          buildInputs = lib.optionals hasCurl [
            pkgs.curl
            pkgs.zlib
          ];
          buildType = if release then "release" else "debug";
          buildPhase = ''
            runHook preBuild
            # Prune workspace-only records after narrowing members; registry inputs stay vendored.
            cargo metadata --offline --format-version 1 > /dev/null
            ${command}
            runHook postBuild
          '';
          doCheck = false;
        };
      test =
        name: packages: flags:
        mkRust {
          inherit name packages;
          command = ''
            cargo test --locked --offline ${lib.concatMapStringsSep " " (p: "-p ${p}") packages} ${flags}
            cargo test --locked --offline ${lib.concatMapStringsSep " " (p: "-p ${p}") packages} --doc
          '';
        };
      allPackages = map (path: manifests.${path}.package.name) members;
      integrationPackages = lib.filter (
        name:
        lib.hasInfix "integration" name
        || name == "phenix-storage-graph"
        || name == "phenix-storage-plugin"
        || name == "phenix-agent"
        || name == "phenix-agent-cli"
        || lib.hasPrefix "phenix-frontend-" name
        || lib.hasPrefix "phenix-credentials" name
        || name == "phenix-provider"
        || lib.hasPrefix "phenix-provider-" name
      ) allPackages;
      docSource = lib.fileset.toSource {
        root = ./.;
        fileset = lib.fileset.unions [
          ./AGENTS.md
          ./CONTRIBUTING.md
          ./GLOSSARY.md
          ./docs
          ./packages
        ];
      };
      checkConfig = import ./ci/flake-check-config.nix;
    in
    {
      lib.flakeCiWorkflow = phenix-flake-ci.lib.mkFlakeCiWorkflow {
        ci = checkConfig.ci;
        configPath = "ci/flake-check-config.nix";
        libraryRef = phenix-flake-ci.rev;
      };
      packages.${system} = {
        kernel-smoke = mkRust {
          name = "kernel-smoke";
          packages = [ "phenix-kernel" ];
          release = true;
          command = "cargo build --locked --offline -p phenix-kernel --release --example basic";
          installPhase = ''
            mkdir -p "$out/bin"
            install -m755 target/release/examples/basic "$out/bin/kernel-smoke"
            "$out/bin/kernel-smoke"
          '';
        };
        phenix-agent = mkRust {
          name = "agent-cli";
          packages = [ "phenix-agent-cli" ];
          release = true;
          command = "cargo build --locked --offline -p phenix-agent-cli --release";
          installPhase = ''
            mkdir -p "$out/bin"
            install -m755 target/release/phenix-agent "$out/bin/phenix-agent"
            printf 'smoke\n' | "$out/bin/phenix-agent" run --frontend terminal --profile local --provider fake --database :memory:
            printf 'smoke\n' | "$out/bin/phenix-agent" run --frontend terminal --profile advanced --provider fake --database :memory:
          '';
        };
      };
      checks.${system} = {
        docs = pkgs.runCommand "phenix-doc-links" { nativeBuildInputs = [ pkgs.python3 ]; } ''
          python3 ${./ci/check-doc-links.py} ${docSource}
          touch $out
        '';
        workflow = pkgs.runCommand "phenix-workflow-sync" { } ''
          diff -u ${pkgs.writeText "flake-ci.yml" self.lib.flakeCiWorkflow} ${./.github/workflows/flake-ci.yml}
          touch $out
        '';
        kernel-smoke = self.packages.${system}.kernel-smoke;
        agent-cli = self.packages.${system}.phenix-agent;
        format =
          pkgs.runCommand "phenix-format"
            {
              nativeBuildInputs = [
                pkgs.cargo
                pkgs.rustfmt
                pkgs.nixfmt
              ];
            }
            ''
              cp -r ${sourceFor members} source
              chmod -R u+w source
              cp ${./Cargo.toml} source/Cargo.toml
              cd source
              cargo fmt --all --check
              nixfmt --check ${./flake.nix} ${./ci/flake-check-config.nix}
              touch $out
            '';
        clippy = mkRust {
          name = "clippy";
          packages = allPackages;
          command = "cargo clippy --locked --offline --workspace --all-targets -- -D warnings";
        };
        storage = test "storage" [ "phenix-storage" "phenix-schema" ] "--all-targets";
        graph = mkRust {
          name = "graph";
          packages = [ "phenix-graph" ];
          command = ''
            cargo test --locked --offline -p phenix-graph --all-targets
            cargo test --locked --offline -p phenix-graph -p phenix_port_args_derive --doc
          '';
        };
        kernel = test "kernel" [ "phenix-kernel" ] "--all-targets";
        agent-construction = mkRust {
          name = "agent-construction";
          packages = [ "phenix-agent" ];
          command = ''
            cargo test --locked --offline -p phenix-agent --example mock --test frontend --test tool_extension --test real_harness --test model_provider --test diagnostics --test context --test turn_driver --test conversation -- --nocapture
          '';
        };
        derived = test "derived" [ "phenix-storage-graph" ] "--test derived --test derived_plugins";
        no-default = mkRust {
          name = "no-default";
          packages = allPackages;
          command = ''
            cargo test --locked --offline ${
              lib.concatMapStringsSep " " (p: "-p ${p}") allPackages
            } --no-default-features --lib --tests
            cargo test --locked --offline --workspace --no-default-features --doc
            # Workspace dependents can re-enable graph's default features.
            cargo test --locked --offline -p phenix-graph --no-default-features --lib --tests
            cargo test --locked --offline -p phenix-graph --no-default-features --doc
          '';
        };
        integration =
          if integrationPackages == [ ] then
            test "integration" [ "phenix-kernel" ] "--test storage"
          else
            test "integration" ([ "phenix-kernel" ] ++ integrationPackages) "--all-targets";
      };
      devShells.${system}.default = pkgs.mkShell {
        packages = [
          pkgs.cargo
          pkgs.rustc
          pkgs.rustfmt
          pkgs.clippy
          pkgs.pkg-config
          pkgs.curl
          pkgs.zlib
          pkgs.binutils
          pkgs.lld
        ];
      };
      # Lifecycle pin check. Report-only until this flake takes nixpkgs from
      # phenix-pins (rule 4); see phenix-flake-ci docs/lifecycle.md.
      apps.${system}.pin-policy = {
        type = "app";
        program = "${
          phenix-flake-ci.lib.mkPinPolicyApp {
            inherit pkgs;
            owner = "matthis-k";
            repoPattern = "^phenix";
            checks = [
              "branch"
              "shared"
            ];
            mode = "report";
            sharedInput = "phenix-pins";
          }
        }/bin/pin-policy";
      };
      formatter.${system} = pkgs.nixfmt;
    };
}
