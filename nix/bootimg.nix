# An Android boot image (header v2) holding the loader kernel, the loader
# initramfs and the device tree, for the `boot` partition. ABL loads it
# exactly as it loads U-Boot's today.
{ lib, pkgs }:
{ kernel
, initramfs
, deviceTree # relative to the kernel's dtbs, e.g. "qcom/sm7325-nothing-spacewar.dtb"
, cmdline ? ""
, headerVersion ? 2
, pagesize ? 4096
, base ? "0x00000000"
, kernel_offset ? "0x00008000"
, ramdisk_offset ? "0x01000000"
, second_offset ? "0x00000000"
, tags_offset ? "0x00000100"
, name ? "nixmo-loader-boot"
, ...
}:

let
  # The loader must not let the kernel switch off what it doesn't drive
  # itself: the display stays up on the bootloader's framebuffer.
  baseCmdline = "clk_ignore_unused pd_ignore_unused regulator_ignore_unused panic=10";
in
pkgs.buildPackages.runCommand name
  {
    nativeBuildInputs = [ pkgs.buildPackages.android-tools ];
    passthru = { inherit kernel initramfs; };
  }
  ''
    mkdir -p $out
    mkbootimg \
      --kernel ${kernel}/Image \
      --ramdisk ${initramfs}/initrd \
      --dtb ${kernel}/dtbs/${deviceTree} \
      --base ${base} \
      --kernel_offset ${kernel_offset} \
      --ramdisk_offset ${ramdisk_offset} \
      --second_offset ${second_offset} \
      --tags_offset ${tags_offset} \
      --pagesize ${toString pagesize} \
      --header_version ${toString headerVersion} \
      --cmdline ${lib.escapeShellArg (lib.concatStringsSep " " (lib.filter (s: s != "") [ baseCmdline cmdline ]))} \
      -o $out/loader-boot.img
    ln -s ${kernel}/Image $out/Image
    ln -s ${initramfs}/initrd $out/initrd
    ln -s ${kernel}/dtbs/${deviceTree} $out/${baseNameOf deviceTree}
  ''
