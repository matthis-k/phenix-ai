# Read by the CI build layer: which system's checks to build, and the cache key.
{
  schemaVersion = 1;
  system = "x86_64-linux";
  shardCount = 3;
  strategy = "generic";
  strategyOptions = { };
  checkHints = { };
  prebuildTargets = [ ];
  cache = {
    keyPrefix = "phenix-checks";
    keyFiles = [
      "flake.lock"
      "Cargo.lock"
    ];
  };
}
