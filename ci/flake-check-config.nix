# Read by the CI build layer: which system's checks to build, and the cache key.
{
  schemaVersion = 1;
  system = "x86_64-linux";
  shardCount = 3;
  strategy = "generic";
  strategyOptions = { };
  checkHints = { };
  prebuildTargets = [ ];
  # Slow checks that pull requests leave to the full run on dev. Clippy still
  # compiles every package and test target before a merge.
  deferredChecks = [
    "agent-cli" # release build
    "agent-plugins" # launcher build with outside plugins
    "integration" # providers, credentials and frontends across packages
    "kernel-smoke" # release build
    "no-default" # repeats the test suites without default features
  ];
  cache = {
    keyPrefix = "phenix-checks";
    keyFiles = [
      "flake.lock"
      "Cargo.lock"
    ];
  };
}
