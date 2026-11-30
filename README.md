# NixMo-Loader

A kexec boot loader for NixMo phones. It replaces U-Boot in the Android
`boot` partition with a small Linux kernel and an initramfs whose `/init`
is `nixmo-loader`: it shows the NixOS generations from the standard
systemd-boot entries, lets you pick one with the volume and power keys,
and kexecs into it. When the phone was switched on by plugging in a
charger, it shows a charging screen instead.

Status: **experimental**, in daily use on the Nothing Phone (1) (Spacewar):
menu, kexec into NixOS, charging screen with USB-PD.

## How it boots

```
ABL ─▶ boot.img: loader kernel + initramfs ─▶ nixmo-loader (PID 1)
        mount userdata (read-only)
        started by a charger? ─▶ charging screen (hold power to go on)
        read /boot/loader/loader.conf and entries/*.conf
        menu, with a countdown to the default
        fix up the generation's device tree ─▶ kexec_load ─▶ its kernel
```

## The screen

Laid out like Android's ABL fastboot menu:

- **Top bar**: the current choice (`NixOS 42`, `NixOS 42 (specialisation)`,
  `Restart bootloader`, `Reboot`, `Power off`) in large text, with its
  position (`3/7`). Volume up/down cycle through the choices, power takes
  the one shown.
- Under it: *Press Volume key to select generation or action, press power
  key to select*.
- `LABEL - value` lines about the choice (GENERATION, SPECIALISATION,
  SYSTEM, LINUX, BUILT ON, DEFAULT), a divider, then the device (PRODUCT,
  SERIAL NUMBER, BATTERY, LOADER) and the countdown (STARTING).

Colours are from the Nix palette: Argentinian Blue (`#5fb8f2`) for text,
Afghani Blue (`#4d6fb7`) for the bar, divider and battery, on black (the
panel is OLED: black pixels are off). Errors are red. Text is Noto Sans
Mono at the largest raster `noto-sans-mono-bitmap` has (32 px), scaled
by a whole number to about 30 columns; the bar uses the next scale up.

The loader draws on the framebuffer ABL already set up (the
`simple-framebuffer` in the device tree). Its kernel must not drive the
display itself, so the generation finds it as it does after U-Boot.

`nixmo-loader screenshot [--root DIR] [--charging 84] out.ppm` renders
either screen at 1080x2400 on a PC.

## Generations: systemd-boot entries

The loader reads what NixOS's systemd-boot builder writes, and the NixOS
side writes exactly that, without bootctl or an EFI system partition:

- kernels, initrds and device trees copied to
  `/boot/EFI/nixos/<store dir>-<file>.efi`;
- one entry per generation and specialisation,
  `/boot/loader/entries/nixos-<sha256 of the entry>.conf`:

  ```
  title NixOS
  version Generation 42 NixOS Xantusia 26.11.20261008.e7439b6 (Linux 7.2.9), built on 2026-11-30
  linux /EFI/nixos/…-linux-7.2.9-Image.efi
  initrd /EFI/nixos/…-initrd-linux-7.2.9-initrd.efi
  options init=/nix/store/…-nixos-system-…/init …
  machine-id …
  devicetree /EFI/nixos/…-sm7325-nothing-spacewar.dtb.efi
  sort-key nixos
  ```
- `/boot/loader/loader.conf`: `timeout`, `default nixos-<sha256>.conf`,
  `editor 0`, `console-mode keep`.

All of it comes from each generation's bootspec (`boot.json`), including
the `org.nixos.systemd-boot` extension (sort key, device tree). The loader
sorts entries and picks the default as systemd-boot does (boot counter
suffixes such as `+3` are understood), and decodes the `version` line back
into generation, system, kernel and build date for the screen. Paths are
relative to `$BOOT` (`/boot` on the root filesystem), as in the spec.

## Kexec

`kexec_load`, not `kexec_file_load`: on arm64 the latter always passes the
next kernel the *running* kernel's device tree, so it can't boot a
generation with its own DTB. The loader places the kernel (2 MiB aligned),
initrd and DTB in free RAM itself, avoiding the reserved-memory regions of
both device trees, plus a 40-byte purgatory that sets x0 to the DTB and
jumps to the kernel. No kexec-tools.

The device tree gets what U-Boot puts in today: the `/memory` nodes and
`serial-number` from the device tree ABL gave the loader
(`/sys/firmware/fdt`; `androidboot.serialno` as a fallback), and `/chosen`
with `bootargs`, the initrd range, `kaslr-seed` and `rng-seed`.

## Charging

ABL starts the boot image with `androidboot.mode=charger` when the phone
was off and a charger was plugged in. Then, instead of the menu:

- the battery level (outline and fill), percentage and status;
- "Fast Charging" instead of "Charging" when the charger supplies more
  than 5 V (a USB-PD contract);
- how fast: the charger's power, voltage and current (`8.5W 8.8V 0.9A`),
  the battery's current (`BATT +1.41A`; + charging, - discharging), and
  time to full when the firmware estimates it;
- the screen goes black after 10 s and comes back on any key (so no
  burn-in shifting is needed);
- holding power for 2 s goes on to the menu (and its countdown);
- unplugging the charger for 3 s powers the phone off, but only after the
  charger has been seen online (before the ADSP reports, the battery
  driver claims nothing is plugged in).

On Spacewar the battery is read through the ADSP (`qcom_battmgr` over
`pmic_glink`). The loader binds the root's `/nix` at `/nix` (the firmware
directory is a tree of /nix/store links), points the firmware loader at
the default generation's `firmware_class.path` and starts the `adsp`
remoteproc: in charger mode before the charging screen, on a normal boot
in the background for the menu's BATTERY line. Before kexec it waits for
the start to finish and stops it again.

USB-PD above 5 V needs all three pmic_glink clients running: battmgr,
UCSI (which needs dwc3 dual-role, for its role switch) and alt-mode (which
waits for the connector's Type-C mux, an FSA4480 on GENI I2C on
Spacewar). With any of them missing the ADSP stays at 5 V. Modelled on
postmarketOS's charging-sdl.

## NixOS side

```nix
imports = [ nixmo-loader.nixosModules.default ];
boot.loader.nixmo-kexec.enable = true;   # configurationLimit = 10
```

On every switch this runs `nixmo-loader install` (countdown from
`boot.loader.timeout`; default = the generation being switched to). If
`boot.loader.generic-extlinux-compatible` is enabled, extlinux.conf is
still written as well, so U-Boot keeps working while the loader is tried.

## Building

```
nix build .#nixmo-loader-static   # the aarch64 musl PID 1 binary
nix build .#initramfs             # /init = the above
nix build .#default               # for the host (install, menu --sim, screenshot)
nix flake check                   # unit tests
```

The static build uses rust-overlay's prebuilt `aarch64-unknown-linux-musl`
standard library and rust-lld, so it cross-builds from x86_64 without
building a toolchain.

`lib.mkLoaderKernel` and `lib.mkLoaderBootimg` build a device's loader
kernel and `boot.img`. NixMo uses them as its default boot method: a device
flake only provides its loader kernel fragment (`loader.kernelFragments`
in its device.nix); NixMo builds the boot image, enables
`boot.loader.nixmo-kexec`, and writes the first boot entries into the
system image at build time (`nixmo-loader install --root`, with
`boot.loader.nixmo-kexec.installArgs`).

## Trying it without flashing anything

```
nixmo-loader menu --root DIR --sim                 # the menu in a terminal
```

On the phone, from the running system (as root):

```
nixmo-loader install --device-tree qcom/sm7325-nothing-spacewar.dtb \
    /nix/var/nix/profiles/system
nixmo-loader boot nixos-<sha256> --dry-run    # print the memory plan
nixmo-loader boot nixos-<sha256> --load-only  # then: systemctl kexec
```

Kexec from a running system works on Spacewar except that the modem does
not come back (rmtfs memory is still assigned to it; see the Spacewar
hardware notes). That does not apply to the loader, whose kernel never
starts the modem.

## Layout

| File | |
|---|---|
| `src/bls.rs` | Entries and loader.conf: parsing, sorting, default, decoding the version line |
| `src/install.rs` | `install`: systemd-boot files from the bootspecs |
| `src/fdt.rs` | Flattened device tree reader/writer |
| `src/kexec.rs` | Image header, memory plan, DT fixups, purgatory, `kexec_load` |
| `src/ui.rs`, `src/fb.rs`, `src/input.rs` | Screens, framebuffer, evdev/terminal keys |
| `src/battery.rs` | power_supply, charger boot detection, ADSP start/stop |
| `src/init.rs` | PID 1: mounts, finding `userdata`, reboots |
| `nix/module.nix` | `boot.loader.nixmo-kexec` |

## License

LGPL-2.1. See [LICENSE](LICENSE).
