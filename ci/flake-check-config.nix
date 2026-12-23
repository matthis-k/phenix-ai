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
    # Store snapshots may be reused across lock changes; exact Nix paths
    # still determine which outputs satisfy the current check inventory.
    keyFiles = [ ];
  };
}
