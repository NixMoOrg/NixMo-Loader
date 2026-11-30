{
  description = "NixMo-Loader: a kexec boot loader for NixMo phones";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    rust-overlay.url = "github:oxalica/rust-overlay";
    rust-overlay.inputs.nixpkgs.follows = "nixpkgs";
    flake-utils.url = "github:numtide/flake-utils";
  };

  outputs =
    {
      self,
      nixpkgs,
      rust-overlay,
      flake-utils,
      ...
    }:
    let
      # The loader runs on the phone as a static musl binary (PID 1 of its
      # initramfs). Built with rust-overlay's prebuilt aarch64-musl standard
      # library and rust-lld, so cross-building it from x86_64 does not have
      # to build a cross toolchain first.
      staticTarget = "aarch64-unknown-linux-musl";
    in
    flake-utils.lib.eachSystem [ "x86_64-linux" "aarch64-linux" ] (
      system:
      let
        overlays = [ (import rust-overlay) ];
        pkgs = import nixpkgs {
          inherit system overlays;
        };

        # Choose your channel; you used beta:
        rustToolchain = pkgs.rust-bin.beta.latest.default.override {
          extensions = [
            "rust-src"
            "clippy"
            "rustfmt"
          ];
          targets = [ staticTarget ];
        };

        staticToolchain = pkgs.rust-bin.stable.latest.minimal.override {
          targets = [ staticTarget ];
        };

        version = (pkgs.lib.importTOML ./Cargo.toml).package.version;

        nixmo-loader-static = pkgs.stdenv.mkDerivation {
          pname = "nixmo-loader-static";
          inherit version;
          src = pkgs.lib.fileset.toSource {
            root = ./.;
            fileset = pkgs.lib.fileset.unions [ ./Cargo.toml ./Cargo.lock ./src ];
          };
          cargoDeps = pkgs.rustPlatform.importCargoLock { lockFile = ./Cargo.lock; };
          nativeBuildInputs = [ staticToolchain pkgs.rustPlatform.cargoSetupHook ];
          buildPhase = ''
            runHook preBuild
            export RUSTFLAGS="-C linker=rust-lld -C link-self-contained=yes -C target-feature=+crt-static"
            cargo build --release --frozen --target ${staticTarget}
            runHook postBuild
          '';
          installPhase = ''
            runHook preInstall
            install -Dm755 target/${staticTarget}/release/nixmo-loader $out/bin/nixmo-loader
            runHook postInstall
          '';
          meta.mainProgram = "nixmo-loader";
        };

        # The loader's initramfs: the static binary as /init, plus the two
        # device nodes every initramfs needs. Without /dev/console the
        # kernel starts /init with fds 0-2 closed, and Rust's runtime then
        # opens /dev/null for them before main() -- or aborts if it can't,
        # which killed PID 1 (kernel panic, reboot, boot loop). A Nix build
        # can't mknod, so the cpio is written by bsdtar from an mtree spec.
        initramfs = pkgs.runCommand "nixmo-loader-initramfs" { nativeBuildInputs = [ pkgs.libarchive ]; } ''
          mkdir -p $out
          cat > spec <<EOF
          #mtree
          /set uname=root gname=root uid=0 gid=0 time=0
          . type=dir mode=0755
          ./dev type=dir mode=0755
          ./dev/console type=char mode=0600 device=native,5,1
          ./dev/null type=char mode=0666 device=native,1,3
          ./proc type=dir mode=0755
          ./sys type=dir mode=0755
          ./run type=dir mode=0755
          ./sysroot type=dir mode=0755
          ./init type=file mode=0755 contents=${nixmo-loader-static}/bin/nixmo-loader
          EOF
          bsdtar --format newc -cf - @spec | gzip -9n > $out/initrd
        '';
      in
      {
        packages = {
          default = pkgs.callPackage ./nix/package.nix { };
          inherit nixmo-loader-static initramfs;
        };

        checks.default = self.packages.${system}.default.overrideAttrs { doCheck = true; };

        devShells.default =
          with pkgs;
          mkShell {
            buildInputs = [
              openssl
              pkg-config
              eza
              fd
              rustToolchain
              rust-analyzer
            ];

            shellHook = ''
              alias ls=eza
              alias find=fd
            '';
          };
      }
    )
    // {
      nixosModules.default = ./nix/module.nix;

      lib = {
        # The loader kernel for a device: its kernel source and patches,
        # configured from allnoconfig + nix/kconfig.base + `fragments`.
        # `pkgs` must target aarch64-linux (native or pkgsCross).
        mkLoaderKernel = { pkgs }: import ./nix/kernel.nix { inherit pkgs; inherit (pkgs) lib; };

        # boot.img with the loader kernel and initramfs (the static loader
        # built on `pkgs`' build platform unless `initramfs` is given).
        mkLoaderBootimg =
          { pkgs }:
          args:
          import ./nix/bootimg.nix { inherit pkgs; inherit (pkgs) lib; } (
            { initramfs = self.packages.${pkgs.stdenv.buildPlatform.system}.initramfs; } // args
          );
      };
    };
}
