{
  description = "Nomen — a native desktop file manager with metadata superpowers";

  # Filled by CI. Nix asks before using it.
  nixConfig = {
    extra-substituters = [ "https://nomen.cachix.org" ];
    extra-trusted-public-keys = [ "nomen.cachix.org-1:BjvRHcEHnKxnQP4cSa+sJlys9J2friz1P0N6/0wOVmU=" ];
  };

  inputs = {
    nixpkgs.url = "github:nixos/nixpkgs/nixos-unstable";
    flake-utils.url = "github:numtide/flake-utils";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs = { self, nixpkgs, flake-utils, rust-overlay }:
    flake-utils.lib.eachDefaultSystem (system:
      let
        pkgs = import nixpkgs {
          inherit system;
          overlays = [ rust-overlay.overlays.default ];
        };
        lib = pkgs.lib;
        rustToolchain = pkgs.rust-bin.stable.latest.default.override {
          extensions = [ "rust-src" "rust-analyzer" ];
        };

        # Slint's winit backend dlopen()s the windowing and GL libraries, so
        # they have to be on the library path at runtime, not just link time.
        runtimeLibs = with pkgs; lib.optionals stdenv.isLinux [
          fontconfig
          libGL
          libxkbcommon
          wayland
          libx11
          libxcursor
          libxi
          libxrandr
          libxcb
        ];

        rustPlatform = pkgs.makeRustPlatform {
          cargo = pkgs.rust-bin.stable.latest.minimal;
          rustc = pkgs.rust-bin.stable.latest.minimal;
        };
        manifest = (lib.importTOML ./Cargo.toml).package;

        nomen = rustPlatform.buildRustPackage {
          pname = manifest.name;
          inherit (manifest) version;

          src = lib.fileset.toSource {
            root = ./.;
            fileset = lib.fileset.unions [
              ./Cargo.toml
              ./Cargo.lock
              ./build.rs
              ./assets
              ./src
              ./ui
            ];
          };
          cargoLock.lockFile = ./Cargo.lock;

          nativeBuildInputs = [ pkgs.pkg-config ];
          # nixpkgs makes zstd-sys use the system's zstd.
          buildInputs = [ pkgs.zstd ] ++ lib.optionals pkgs.stdenv.isLinux [ pkgs.fontconfig ];

          # For running the thumbnailers of other programs safely.
          env = lib.optionalAttrs pkgs.stdenv.isLinux {
            NOMEN_BWRAP = lib.getExe pkgs.bubblewrap;
          };

          # CI runs the tests. Some need extended attributes, which the
          # build sandbox may not have.
          doCheck = false;

          postInstall = lib.optionalString pkgs.stdenv.isLinux ''
            install -Dm644 assets/nomen.desktop -t $out/share/applications
            install -Dm644 ui/icons/nomen.png -t $out/share/icons/hicolor/128x128/apps
          '';

          # Not LD_LIBRARY_PATH, which the programs that Nomen opens files
          # with would inherit.
          postFixup = lib.optionalString pkgs.stdenv.isLinux ''
            patchelf --add-rpath ${lib.makeLibraryPath runtimeLibs} $out/bin/nomen
          '';

          meta = {
            inherit (manifest) description;
            homepage = manifest.repository;
            license = lib.licenses.gpl3Plus;
            mainProgram = "nomen";
            platforms = lib.platforms.unix;
          };
        };
      in
      {
        packages.default = nomen;

        devShells.default = pkgs.mkShell {
          packages = with pkgs; [
            rustToolchain
            pkg-config
            commitlint
          ] ++ runtimeLibs;

          env.LD_LIBRARY_PATH = lib.makeLibraryPath runtimeLibs;

          shellHook = ''
            echo "Nomen development environment loaded"
            echo "  cargo run          - Run Nomen"
            echo "  cargo test         - Run the test suite"
            echo "  cargo build -r     - Build an optimised binary"
          '';
        };
      }
    );
}
