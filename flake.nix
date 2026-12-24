{
  description = "Phenix graph, storage, plugin, and kernel foundation";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/e7a3ca8092b61ff85b6a45bf863ea2b2d6a661b3";
  inputs.phenix-flake-ci.url = "github:matthis-k/phenix-flake-ci/879b142e7dbcfc233f5d86f06fdcefc6a6d2feb5";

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
      workspaceManifests = lib.genAttrs members (
        path: builtins.fromTOML (builtins.readFile (./. + "/${path}/Cargo.toml"))
      );
      memberFor =
        name:
        lib.findFirst (
          path: workspaceManifests.${path}.package.name == name
        ) (throw "Missing Cargo package ${name}") members;
      # Include dev/build dependencies too: semantic tests and examples need both.
      closure =
        manifests: roots:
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
      workspaceDeps = pkgs.rustPlatform.importCargoLock {
        lockFile = ./Cargo.lock;
        allowBuiltinFetchGit = true;
      };
      # Plugins of the packaged launcher; `override` replaces the selection.
      selectPlugins = import ./nix/agent-plugins.nix {
        inherit lib pkgs;
        manifests = workspaceManifests;
        lock = lib.importTOML ./Cargo.lock;
        launcher = "packages/phenix-agent-cli";
        catalog = lib.importJSON ./packages/phenix-agent-cli/plugins.json;
        linked = [ "phenix-provider-openai" ];
      };
      mkAgent =
        {
          plugins ? (defaults: defaults),
          release ? true,
        }:
        let
          selection = selectPlugins plugins;
        in
        mkRust {
          name = "agent-cli";
          packages = [ "phenix-agent-cli" ];
          inherit release;
          command = "cargo build --locked --offline -p phenix-agent-cli ${lib.optionalString release "--release"}";
          inherit (selection) manifests roots prepare;
          cargoDeps =
            if selection.lock == null then
              workspaceDeps
            else
              pkgs.rustPlatform.importCargoLock {
                lockFileContents = selection.lock;
                allowBuiltinFetchGit = true;
              };
          installPhase = ''
            mkdir -p "$out/bin"
            install -m755 target/${if release then "release" else "debug"}/phenix-agent "$out/bin/phenix-agent"
            # Loads every selected plugin, so an invalid one fails the build.
            "$out/bin/phenix-agent" provider list
            printf 'smoke\n' | "$out/bin/phenix-agent" run --frontend terminal --profile local --provider fake --database :memory:
            printf 'smoke\n' | "$out/bin/phenix-agent" run --frontend terminal --profile advanced --provider fake --database :memory:
          '';
        };
      mkRust =
        {
          name,
          packages,
          command,
          release ? false,
          installPhase ? "mkdir -p $out; touch $out/passed",
          # A build may replace member manifests, add member paths and edit
          # the unpacked source; `mkAgent` uses this to select plugins.
          manifests ? workspaceManifests,
          roots ? [ ],
          prepare ? "",
          cargoDeps ? workspaceDeps,
        }:
        let
          paths = closure manifests (map memberFor packages ++ roots);
          hasCurl = lib.any (path: lib.elem path paths) [
            "packages/phenix-provider-sse"
            "packages/phenix-credentials"
          ];
          # Newer nixpkgs make Cargo builds link SQLite from nixpkgs even when a
          # crate bundles it, so consumers that follow their own need it here.
          hasSqlite = lib.elem "packages/phenix-storage" paths;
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
          postUnpack = ''
            cp ${manifest} "$sourceRoot/Cargo.toml"
            ${prepare}
          '';
          nativeBuildInputs = [ pkgs.clippy ] ++ lib.optional (hasCurl || hasSqlite) pkgs.pkg-config;
          buildInputs =
            lib.optionals hasCurl [
              pkgs.curl
              pkgs.zlib
            ]
            ++ lib.optional hasSqlite pkgs.sqlite;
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
      allPackages = map (path: workspaceManifests.${path}.package.name) members;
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
      # Lifecycle pin check. Report-only until this flake takes nixpkgs from
      # phenix-pins (rule 4); see phenix-flake-ci docs/lifecycle.md.
      maintenance = import ./ci/maintenance.nix {
        inherit pkgs system phenix-flake-ci;
        pinPolicy = {
          owner = "matthis-k";
          repoPattern = "^phenix";
          checks = [
            "branch"
            "shared"
          ];
          mode = "report";
          sharedInput = "phenix-pins";
        };
      };
    in
    {
      packages.${system} = maintenance.packages.${system} // {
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
        phenix-agent = lib.makeOverridable mkAgent { };
      };
      checks.${system} = {
        docs = pkgs.runCommand "phenix-doc-links" { nativeBuildInputs = [ pkgs.python3 ]; } ''
          python3 ${./ci/check-doc-links.py} ${docSource}
          touch $out
        '';
        kernel-smoke = self.packages.${system}.kernel-smoke;
        agent-cli = self.packages.${system}.phenix-agent;
        # A trimmed selection plus one data and one Rust plugin from outside.
        agent-plugins =
          let
            agent = self.packages.${system}.phenix-agent.override {
              release = false;
              plugins =
                defaults:
                lib.getAttrs [ "protocols.basic" "provider.groq" ] defaults
                // {
                  "provider.example-data" = {
                    provider = {
                      id = "example-data";
                      endpoint = "https://api.example.com/v1";
                      auth = "bearer";
                      protocol.chat-completions.route = "chat/completions";
                    };
                  };
                  "provider.example-rust" = {
                    plugin = {
                      src = ./verification/agent-plugin;
                      package = "phenix-agent-plugin-verification";
                      entry = "phenix_agent_plugin_verification::definition";
                    };
                  };
                };
            };
          in
          pkgs.runCommand "phenix-agent-plugins" { } ''
            ${agent}/bin/phenix-agent provider list | tee actual
            echo '["example-data","example-rust","groq"]' | diff - actual
            touch $out
          '';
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
              nixfmt --check ${./flake.nix} ${./ci/flake-check-config.nix} ${./nix/agent-plugins.nix}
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
      apps.${system} = maintenance.apps.${system};
      formatter.${system} = pkgs.nixfmt;
    };
}
