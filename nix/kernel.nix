# The loader kernel: the device's kernel source (and patches, so the device
# tree matches), configured from allnoconfig with kconfig.base and the
# device's fragments only. `pkgs` targets aarch64 (natively or cross).
{ lib, pkgs }:
{ src
, version
, patches ? [ ]
, fragments ? [ ]
, pname ? "nixmo-loader-kernel"
}:

let
  patchedSrc =
    if patches == [ ] then src
    else pkgs.buildPackages.applyPatches { name = "${pname}-src"; inherit src patches; };

  fragmentFiles = [ ./kconfig.base ] ++ fragments;

  makeFlags = [
    "ARCH=arm64"
    "CROSS_COMPILE=${pkgs.stdenv.cc.targetPrefix}"
    "HOSTCC=${pkgs.buildPackages.stdenv.cc}/bin/cc"
  ];

  configfile = pkgs.stdenv.mkDerivation {
    pname = "${pname}-config";
    inherit version;
    src = patchedSrc;
    depsBuildBuild = [ pkgs.buildPackages.stdenv.cc ];
    nativeBuildInputs = with pkgs.buildPackages; [ bc bison flex perl ];
    dontConfigure = true;
    buildPhase = ''
      cat ${lib.concatMapStringsSep " " (f: "${f}") fragmentFiles} > all.fragment
      KCONFIG_ALLCONFIG=all.fragment make ${lib.escapeShellArgs makeFlags} allnoconfig

      # A =y that Kconfig dropped (unmet dependency, typo, renamed symbol)
      # would otherwise only show up as a missing driver on the phone.
      missing=""
      for opt in $(grep -ho '^CONFIG_[A-Z0-9_]*=y' all.fragment | cut -d= -f1 | sort -u); do
        grep -qx "$opt=y" .config || missing="$missing $opt"
      done
      for opt in $(grep -ho '^# CONFIG_[A-Z0-9_]* is not set' all.fragment | cut -d' ' -f2 | sort -u); do
        if grep -q "^$opt=" .config; then missing="$missing !$opt"; fi
      done
      if [ -n "$missing" ]; then
        echo "loader kernel config: not as requested:$missing" >&2
        exit 1
      fi
    '';
    installPhase = "cp .config $out";
  };

  kernel = pkgs.linuxManualConfig {
    inherit version configfile;
    src = patchedSrc;
    modDirVersion = version;
    config = { CONFIG_MODULES = "n"; };
  };
in
kernel.overrideAttrs (old: {
  pname = pname;
  passthru = (old.passthru or { }) // { inherit configfile; };
})
