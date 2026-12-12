{
  inputs = {
    flake-utils.url = "github:numtide/flake-utils";
    nixpkgs.url = "github:nixos/nixpkgs?ref=nixos-unstable";
  };

  outputs =
    {
      self,
      nixpkgs,
      flake-utils,
      ...
    }:
    flake-utils.lib.eachDefaultSystem (
      system:
      let
        pkgs = import nixpkgs {
          inherit system;
        };
      in
      with pkgs;
      rec {
        # `nix run github:mathkimchi/sonamu`
        packages.default = rustPlatform.buildRustPackage {
          pname = "sonamu";
          version = "0.1.0";
          src = ./.;
          cargoLock = {
            lockFile = ./Cargo.lock;
            allowBuiltinFetchGit = true; # smithay from git
          };
          cargoBuildFlags = [
            "-p"
            "sonamu_sde"
          ];
          doCheck = false;

          nativeBuildInputs = [
            pkg-config
            autoPatchelfHook
          ];
          buildInputs = [
            libxkbcommon
            fontconfig
            udev
            seatd
            libgbm
            libinput
            wayland
            vulkan-loader
            libX11
            libXcursor
            libXi
            libXrandr
          ];
          # Loaded at runtime (dlopen), so added to the binaries' runpath
          runtimeDependencies = [
            libGL
            vulkan-loader
            libxkbcommon
            wayland
          ];

          # Display manager session (`assets/session`); NixOS: `services.displayManager.sessionPackages`
          postInstall = ''
            install -Dm755 assets/session/sonamu-session -t $out/bin
            install -Dm644 assets/session/sonamu.desktop -t $out/share/wayland-sessions
            install -Dm644 assets/session/sonamu.service assets/session/sonamu-shutdown.target \
              -t $out/share/systemd/user
            substituteInPlace $out/share/systemd/user/sonamu.service \
              --replace-fail /usr/bin/sonamu_sde $out/bin/sonamu_sde
            substituteInPlace $out/bin/sonamu-session \
              --replace-fail "exec sonamu_sde" "exec $out/bin/sonamu_sde"
          '';
          passthru.providedSessions = [ "sonamu" ];

          meta.mainProgram = "sonamu_sde";
        };

        devShell = mkShell rec {
          buildInputs = [
            # Fix: linking with `cc` failed
            # rustc # inconsistencies from only downloading rustc here while rustup, cargo, etc come from system
            gcc

            libxkbcommon
            libGL

            # for smithay client toolkit
            pkg-config
            fontconfig

            # for smithay (compositor)
            udev
            seatd
            libgbm
            libinput

            # WINIT_UNIX_BACKEND=wayland
            wayland

            # # for servo
            # clang
            # libclang
            # cmake
            # # make
            # glibc.dev
            # llvmPackages.stdenv
            # # # llvmPackages_22.libc
            # # llvmPackages_22.libllvm
            # # llvmPackages_22.libc-full
            # # llvmPackages_22.clang-unwrapped
            # llvmPackages_20.libc
            # llvmPackages_20.libllvm
            # llvmPackages_20.libc-full
            # llvmPackages_20.clang-unwrapped
            # glib
            # # fontsan dependencies:
            # opentype-sanitizer # ots
            # lz4
            # brotli
            # woff2

            # # something python fails without this
            # python3Packages.pyyaml

            # technically this was for the glyphon demo, but I might need it later anyways
            # https://github.com/iced-rs/iced/issues/2385
            libX11
            libXcursor
            libXrandr
            libXi
            libxcb
            # libxkbcommon
            vulkan-loader

            # for helix
            wgsl-analyzer

            # needed for cargo-update
            openssl
          ];
          LD_LIBRARY_PATH = "${lib.makeLibraryPath buildInputs}";
          # LIBCLANG_PATH = "${}";

          # From https://github.com/iced-rs/iced/issues/2385
          shellHook = ''
            export LD_LIBRARY_PATH="$LD_LIBRARY_PATH:${builtins.toString (pkgs.lib.makeLibraryPath buildInputs)}";
          '';
        };
      }
    );
}
