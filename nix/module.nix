# boot.loader.nixmo-kexec: systemd-boot entries for the NixMo loader.
#
# On every `nixos-rebuild switch`/`boot`, `nixmo-loader install` writes
# exactly what NixOS's systemd-boot builder would (kernels and initrds in
# /boot/EFI/nixos, content-hashed entries in /boot/loader/entries,
# loader.conf), without bootctl or an EFI system partition. The generation
# details come from the bootspec, which carries the same
# `org.nixos.systemd-boot` extension the systemd-boot module adds.
#
# While U-Boot is still what boots the phone, extlinux.conf keeps being
# written too (when generic-extlinux-compatible is enabled), so turning
# this on changes nothing about how the phone boots today.
{ config, lib, pkgs, modulesPath, ... }:

let
  cfg = config.boot.loader.nixmo-kexec;
  extlinux = config.boot.loader.generic-extlinux-compatible;
  timeout = config.boot.loader.timeout;
  dt = config.hardware.deviceTree;

  # The same installer nixpkgs uses for extlinux; ours replaces
  # system.build.installBootLoader, so it has to call it itself.
  extlinuxBuilder = import "${modulesPath}/system/boot/loader/generic-extlinux-compatible/extlinux-conf-builder.nix" {
    inherit lib pkgs;
  };
  extlinuxArgs =
    "-g ${toString extlinux.configurationLimit} -t ${if timeout == null then "-1" else toString timeout}"
    + lib.optionalString (dt.name != null) " -n ${dt.name}"
    + lib.optionalString (!extlinux.useGenerationDeviceTree) " -r";

  installArgs = lib.escapeShellArgs (
    [ "--limit" (toString cfg.configurationLimit)
      "--timeout" (if timeout == null then "menu-force" else toString timeout)
      "--distro-name" config.system.nixos.distroName ]
    # For generations built before this module, whose bootspec has no
    # device tree.
    ++ lib.optionals (dt.name != null) [ "--device-tree" dt.name ]
  );

  install = pkgs.writeShellScript "install-nixmo-kexec" ''
    set -e
    ${lib.optionalString extlinux.enable ''
      ${extlinuxBuilder} ${extlinuxArgs} -d /boot -c "$@"
    ''}
    ${lib.getExe cfg.package} install ${cfg.installArgs} "$@"
  '';
in
{
  options.boot.loader.nixmo-kexec = {
    enable = lib.mkEnableOption "systemd-boot entries for the NixMo kexec loader";

    package = lib.mkOption {
      type = lib.types.package;
      default = pkgs.callPackage ./package.nix { };
      defaultText = lib.literalMD "nixmo-loader built with `pkgs`";
      description = "The nixmo-loader used to write the entries.";
    };

    configurationLimit = lib.mkOption {
      type = lib.types.ints.unsigned;
      default = 10;
      description = "Newest generations to list per profile (0 for all), as systemd-boot's option of the same name.";
    };

    installArgs = lib.mkOption {
      type = lib.types.str;
      readOnly = true;
      default = installArgs;
      defaultText = lib.literalMD "from the options above";
      description = ''
        Arguments `nixmo-loader install` is run with (before the toplevel).
        For image builders, which run the build host's nixmo-loader with
        `--root` on a staged root at build time.
      '';
    };
  };

  config = lib.mkIf cfg.enable {
    assertions = [
      {
        assertion = !config.boot.loader.systemd-boot.enable;
        message = "boot.loader.nixmo-kexec writes the systemd-boot entries itself; don't enable boot.loader.systemd-boot as well.";
      }
    ];

    # As the systemd-boot module does; the menu countdown comes from
    # boot.loader.timeout (null: wait for a choice).
    boot.bootspec.extensions."org.nixos.systemd-boot" = {
      inherit (config.boot.loader.systemd-boot) sortKey;
      devicetree = lib.mkIf (dt.name != null) "${dt.package}/${dt.name}";
    };

    system.build.installBootLoader = lib.mkForce install;
    system.boot.loader.id = lib.mkIf (!extlinux.enable) "nixmo-kexec";
  };
}
