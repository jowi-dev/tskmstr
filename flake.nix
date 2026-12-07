{
  description = "tskmstr - Jira/GitHub ticket CLI + TUI (tm)";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
    flake-utils.url = "github:numtide/flake-utils";
  };

  outputs = { self, nixpkgs, flake-utils }:
    flake-utils.lib.eachDefaultSystem (system:
      let
        pkgs = nixpkgs.legacyPackages.${system};
        # The default shell leaves out rust-analyzer on purpose. opencode
        # starts a language server whenever its binary is on PATH, and each
        # copy costs 1-2 GB of memory, so a dozen agent lanes would start a
        # dozen of them. Agents run cargo check and cargo test themselves.
        defaultShell = pkgs.mkShell {
          buildInputs = [
            pkgs.cargo
            pkgs.rustc
            pkgs.clippy
            pkgs.rustfmt

            pkgs.gh

            pkgs.sccache
          ];

          # Every tm lane builds in its own worktree with its own target/,
          # so without a shared cache each lane recompiles the whole
          # dependency tree. sccache keeps compiled crates in the user's home
          # directory, and registry crates sit at the same path for every
          # worktree, so a second worktree gets cache hits for them. The
          # wrapper is set here only, so `nix build` is unaffected.
          #
          # sccache runs compiles in one shared, daemonized server process,
          # which sits outside every lane's process tree. tm's per-lane
          # footprint (the MEM column and the recorded peaks that
          # `[work] memory_budget_gb` admission uses) therefore leaves those
          # compiles out. If you set `memory_budget_gb`, set it lower to
          # leave room for the sccache server's compiles. The kernel
          # memory-pressure gate still sees that memory.
          RUSTC_WRAPPER = "${pkgs.sccache}/bin/sccache";
        };
      in {
        packages.default = pkgs.rustPlatform.buildRustPackage {
          pname = "tskmstr";
          version = "0.1.0";
          src = ./.;
          cargoLock.lockFile = ./Cargo.lock;
          # The work::git suite integration-tests ShellGitOps against real
          # `git init` repos, so the check phase needs git on PATH. The
          # runs::footprint Linux test spawns perl to hold ~200 MB in a
          # child process, so perl must be on PATH too.
          nativeCheckInputs = [ pkgs.git pkgs.perl ];
          # nixpkgs' cargo setup hook sets LIBSQLITE3_SYS_USE_PKG_CONFIG=1,
          # which overrides rusqlite's `bundled` feature: libsqlite3-sys skips
          # its bundled SQLite and links the system one found by pkg-config.
          # Plain `cargo build` outside Nix still uses the bundled copy.
          nativeBuildInputs = [ pkgs.pkg-config ];
          buildInputs = [ pkgs.sqlite ];
        };

        devShells.default = defaultShell;

        # Opt-in shell for interactive editing: the default shell plus
        # rust-analyzer. Enter it with `nix develop .#editor`. inputsFrom
        # carries over the default shell's packages but not its environment
        # variables, so the sccache wrapper is set again here.
        devShells.editor = pkgs.mkShell {
          inputsFrom = [ defaultShell ];
          packages = [ pkgs.rust-analyzer ];
          RUSTC_WRAPPER = defaultShell.RUSTC_WRAPPER;
        };
      }
    );
}
