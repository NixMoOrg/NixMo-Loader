# nixmo-loader for the platform it is called with (native or cross).
# Used for `nixmo-loader install` on the device; the loader's initramfs
# uses the static build in flake.nix instead.
{ lib, rustPlatform }:

rustPlatform.buildRustPackage {
  pname = "nixmo-loader";
  version = (lib.importTOML ../Cargo.toml).package.version;

  src = lib.fileset.toSource {
    root = ../.;
    fileset = lib.fileset.unions [ ../Cargo.toml ../Cargo.lock ../src ];
  };
  cargoLock.lockFile = ../Cargo.lock;

  meta = {
    description = "A kexec boot loader for NixMo phones";
    license = lib.licenses.lgpl21Only;
    mainProgram = "nixmo-loader";
    platforms = lib.platforms.linux;
  };
}
