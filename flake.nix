{
  description = "Nomen — a native desktop file manager with metadata superpowers";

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
      in
      {
        devShells.default = pkgs.mkShell {
          packages = with pkgs; [
            rustToolchain
            pkg-config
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
