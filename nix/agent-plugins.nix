# Turns a plugin selection into build inputs for the phenix-agent launcher.
#
# A plugin is trusted Rust linked into the launcher, so selecting one changes
# the launcher's manifest, sources and lock, never a running process.
{
  lib,
  pkgs,
  # Workspace member path -> parsed Cargo.toml.
  manifests,
  # Parsed workspace Cargo.lock.
  lock,
  launcher,
  # The launcher's committed plugins.json: plugin name -> contribution kind ->
  # contribution. Contributions written in Rust name their Cargo `package`.
  catalog,
  # Catalog packages the launcher also uses directly. Deselecting their
  # plugin unregisters it but cannot unlink the package.
  linked,
}:
let
  members = lib.mapAttrs' (path: manifest: lib.nameValuePair manifest.package.name path) manifests;
  launcherManifest = manifests.${launcher};
  # Outside plugins must share these exact crates with the launcher: the same
  # type from two sources would not be the same type.
  shared = name: members ? ${name} || name == "phenix-plugin";

  contributions = plugins: lib.concatMap builtins.attrValues (builtins.attrValues plugins);
  packagesOf =
    plugins: lib.catAttrs "package" (lib.filter (item: item ? package) (contributions plugins));

  # The launcher keeps its own version of any crate a plugin locks compatibly.
  release =
    entry:
    let
      parts = lib.versions.splitVersion entry.version;
      leading = lib.lists.findFirstIndex (part: part != "0") 2 parts;
    in
    "${entry.name} ${lib.concatStringsSep "." (lib.take (leading + 1) parts)}";
  workspaceReleases = lib.genAttrs (map release lock.package) (_: true);

  redirect =
    key: dependency:
    let
      name = dependency.package or key;
      fields = removeAttrs (lib.optionalAttrs (builtins.isAttrs dependency) dependency) [
        "branch"
        "git"
        "path"
        "registry"
        "rev"
        "tag"
        "version"
      ];
    in
    if members ? ${name} then
      fields // { path = "../../source/${members.${name}}"; }
    else if name == "phenix-plugin" then
      fields // launcherManifest.dependencies.phenix-plugin
    else
      dependency;

  outside =
    item:
    let
      manifest = lib.importTOML (item.src + "/Cargo.toml");
      lockFile = item.src + "/Cargo.lock";
      tables = lib.genAttrs [ "dependencies" "build-dependencies" ] (
        table: lib.mapAttrs redirect (manifest.${table} or { })
      );
    in
    assert lib.assertMsg (
      manifest.package.name == item.package
    ) "phenix-agent plugins: ${toString item.src} holds ${manifest.package.name}, not ${item.package}";
    {
      inherit (item) src package;
      # Beside the workspace, so the plugin may be a workspace root itself.
      directory = "phenix-agent-plugins/${item.package}";
      # Its tests run in its own repository, not in the launcher build.
      manifest =
        removeAttrs manifest [
          "dev-dependencies"
          "patch"
          "workspace"
        ]
        // tables;
      roots = map (name: members.${name}) (
        lib.filter (name: members ? ${name}) (
          lib.concatMap (lib.mapAttrsToList (key: dependency: dependency.package or key)) (
            builtins.attrValues tables
          )
        )
      );
      locked = lib.optionals (builtins.pathExists lockFile) (
        lib.filter (
          entry: entry ? source && !shared entry.name && !(workspaceReleases ? ${release entry})
        ) (lib.importTOML lockFile).package
      );
    };
  toml = pkgs.formats.toml { };
in
# `choose` maps the committed selection to the wanted one.
choose:
let
  plugins = choose catalog;
  sources = lib.mapAttrsToList (_: lib.head) (
    lib.groupBy (source: source.package) (
      map outside (lib.filter (item: item ? src) (contributions plugins))
    )
  );
  dropped = lib.subtractLists (packagesOf plugins ++ linked) (packagesOf catalog);
  selected = launcherManifest // {
    dependencies =
      removeAttrs launcherManifest.dependencies dropped
      // lib.listToAttrs (
        map (source: lib.nameValuePair source.package { path = "../../../${source.directory}"; }) sources
      );
  };
  # Rendered in Nix, not by a derivation: evaluation must read it to vendor.
  # Lock values are strings and string lists, whose JSON is also TOML.
  selectedLock =
    "version = ${toString lock.version}\n"
    + lib.concatMapStrings (
      entry:
      "\n[[package]]\n"
      + lib.concatStrings (lib.mapAttrsToList (key: value: "${key} = ${builtins.toJSON value}\n") entry)
    ) (lib.unique (lock.package ++ lib.concatMap (source: source.locked) sources));
in
{
  # Outside crates are not workspace members; `roots` keeps the members they use.
  manifests = manifests // {
    ${launcher} = selected // {
      dependencies = removeAttrs selected.dependencies (map (source: source.package) sources);
    };
  };
  roots = lib.concatMap (source: source.roots) sources;
  # Null while the committed lock covers the selection.
  lock = if sources == [ ] then null else selectedLock;
  prepare = ''
    cp ${toml.generate "Cargo.toml" selected} "$sourceRoot/${launcher}/Cargo.toml"
    # What the launcher reads at compile time.
    cp ${
      pkgs.writeText "plugins.json" (
        builtins.toJSON (lib.mapAttrs (_: lib.mapAttrs (_: item: removeAttrs item [ "src" ])) plugins)
      )
    } "$sourceRoot/${launcher}/plugins.json"
  ''
  + lib.optionalString (sources != [ ]) ''
    cp ${pkgs.writeText "Cargo.lock" selectedLock} "$sourceRoot/Cargo.lock"
  ''
  + lib.concatMapStrings (source: ''
    mkdir -p phenix-agent-plugins
    cp -r ${source.src} ${source.directory}
    chmod -R u+w ${source.directory}
    cp ${toml.generate "Cargo.toml" source.manifest} ${source.directory}/Cargo.toml
    rm -f ${source.directory}/Cargo.lock
  '') sources;
}
