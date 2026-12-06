# The CLI optimised with PGO and BOLT, built the way the regular package
# is: by crate2nix's Cargo.nix, where every crate is a derivation that
# runs rustc itself (nixpkgs' buildRustCrate). No cargo is involved, not
# even as a build input. Each expensive stage is a derivation of its own
# (per crate, for the two compilations), so profiles and intermediate
# binaries are cached.
#
# The stages:
#   1. `instrumented`: the workspace compiled with -Cprofile-generate;
#   2. `profiles`: scripts/pgo-train.sh run on those binaries, and the raw
#      profiles merged;
#   3. `pgo`: the workspace compiled again with -Cprofile-use;
#   4. `unwrapped`: BOLT instruments that CLI, the training runs again,
#      and BOLT lays the CLI out anew from what it recorded.
{
  pkgs,
  # Cargo.nix imported with the given `buildRustCrateForPkgs` (and the
  # arguments every build of the workspace shares).
  cargoNixWith,
  # The crate overrides of the regular package (nix/package.nix).
  crateOverrides,
  trainingEnv,
  delegateNix,
}:
let
  inherit (pkgs) lib;
  system = pkgs.stdenv.hostPlatform.system;
  llvm = pkgs.rustc.llvm;
  bolt = pkgs."llvmPackages_${lib.versions.major llvm.version}".bolt;
  trainingSrc = lib.fileset.toSource {
    root = ../.;
    fileset = lib.fileset.unions [
      ../scripts/pgo-train.sh
      ../crates/brix-cli/tests/fixture
    ];
  };
  version = (builtins.fromTOML (builtins.readFile ../Cargo.toml)).workspace.package.version;
  meta = {
    description = "Nix-compatible evaluator optimized with PGO and BOLT";
    mainProgram = "brix";
    license = lib.licenses.lgpl21Plus;
    platforms = [
      "x86_64-linux"
      "aarch64-linux"
    ];
  };

  # The workspace members whose binaries a stage consists of: the CLI, and
  # the driver that trains the evaluator in process (brix-eval's
  # `eval_nixpkgs` example, which crate2nix can build as brix-eval-driver's
  # binary).
  binaries = {
    brix-cli = "brix";
    brix-eval-driver = "eval_nixpkgs";
  };

  # What cargo's release profile (Cargo.toml) adds for a binary, which
  # buildRustCrate does not read: fat LTO, over the bitcode rustc keeps in
  # every rlib. (The profile's `codegen-units = 1` is buildRustCrate's
  # default, and its debug information would not survive BOLT.) And the
  # relocations BOLT needs to move code; they do not change the code.
  binaryRustcOpts = [
    "-Clto=fat"
    "-Clink-arg=-Wl,--emit-relocs"
  ];

  # buildRustCrate lists cargo as a build input for one thing, finding a
  # crate's directory in a source tree when Cargo.nix does not say where
  # it is; Cargo.nix always says. An empty directory in cargo's place
  # keeps cargo out of these builds altogether.
  noCargo = pkgs.emptyDirectory;

  # `build` (a buildRustCrate) passing more options to rustc:
  # - `everywhere` to every compilation, build scripts and procedural
  #   macros included. Instrumentation goes here: an instrumented rlib
  #   calls into the profiling runtime, which rustc links in only when the
  #   program (a build script) or library (a procedural macro) it becomes
  #   part of is compiled with the flag too.
  # - `target` to the code that ends up in the binaries: libraries and
  #   binaries, not build scripts or procedural macros. This is where
  #   cargo applies RUSTFLAGS when it is given a `--target`.
  # Crates keep their names in both stages, whatever the options: the
  # `-C metadata` buildRustCrate derives symbol names from depends on a
  # crate's name, version, features and dependencies only, so a profile
  # from one stage names the functions of the other.
  withRustcOpts =
    {
      everywhere ? [ ],
      target ? [ ],
    }@opts:
    build: {
      __functor =
        _: crate:
        let
          isBinary = binaries ? ${crate.crateName};
          own = crate.extraRustcOpts or [ ];
        in
        build (
          crate
          // {
            extraRustcOptsForBuildRs = (crate.extraRustcOptsForBuildRs or [ ]) ++ everywhere;
            # For a procedural macro, buildRustCrate takes this in place of
            # `extraRustcOpts`.
            extraRustcOptsForProcMacro = own ++ everywhere;
            extraRustcOpts = own ++ everywhere ++ target ++ lib.optionals isBinary binaryRustcOpts;
          }
          // lib.optionalAttrs isBinary {
            # BOLT needs the symbols too.
            dontStrip = true;
          }
        );
      # Cargo.nix overrides the crate overrides of the function it is given.
      override = args: withRustcOpts opts (build.override args);
    };

  # The binaries of the workspace compiled with `opts` ([`withRustcOpts`]),
  # in one bin/ directory.
  stage =
    name: opts:
    let
      cargoNix = cargoNixWith (
        pkgs: withRustcOpts opts (pkgs.buildRustCrate.override { cargo = noCargo; })
      );
      member =
        crate:
        cargoNix.workspaceMembers.${crate}.build.override {
          inherit crateOverrides;
          # What `cargo build` enables: the release package's features.
          features = [ "default" ];
        };
    in
    pkgs.runCommand "brix-${name}-${version}"
      {
        passthru.crates = lib.mapAttrs (crate: _: member crate) binaries;
      }
      ''
        mkdir -p $out/bin
        ${lib.concatStrings (
          lib.mapAttrsToList (crate: binary: ''
            ln -s ${member crate}/bin/${binary} $out/bin/${binary}
          '') binaries
        )}
      '';

  instrumented = stage "pgo-instrumented" { everywhere = [ "-Cprofile-generate" ]; };
  train = bins: ''
    bash ${trainingSrc}/scripts/pgo-train.sh ${bins} ${lib.escapeShellArg system}
  '';
  profiles =
    pkgs.runCommand "brix-pgo-profile-${version}"
      (
        trainingEnv
        // {
          nativeBuildInputs = [ llvm ];
        }
      )
      ''
        mkdir -p $out profiles
        export LLVM_PROFILE_FILE="$PWD/profiles/%m-%p.profraw"
        ${train "${instrumented}/bin"}
        llvm-profdata merge profiles/*.profraw -o $out/merged.profdata
        test -s $out/merged.profdata
      '';
  pgo = stage "pgo" { target = [ "-Cprofile-use=${profiles}/merged.profdata" ]; };
  unwrapped =
    pkgs.runCommand "brix-pgo-bolt-unwrapped-${version}"
      (
        trainingEnv
        // {
          nativeBuildInputs = [
            bolt
            pkgs.patchelf
          ];
          # BOLT's rewritten ELF must not be subsequently patched or stripped.
          dontFixup = true;
          disallowedReferences = [
            pgo
            pgo.crates.brix-cli
          ];
          passthru = { inherit instrumented profiles pgo; };
        }
      )
      ''
        mkdir -p stage instrumented $out/bin $out/share/brix-optimization
        cp ${pgo}/bin/brix stage/brix
        chmod u+w stage/brix
        # The Rust linker adds $out/lib to RPATH, even though this package
        # has no libraries. Drop that reference before BOLT sees the ELF.
        # A local input also keeps BOLT's embedded command line from retaining
        # the intermediate package in the final runtime closure.
        patchelf --shrink-rpath stage/brix
        llvm-bolt stage/brix -instrument -o instrumented/brix \
          --instrumentation-file="$PWD/brix.fdata" --instrumentation-file-append-pid
        # Only ship/optimize the CLI. The driver supplements LLVM's PGO data;
        # BOLT's profile must come from the exact CLI that it will rewrite.
        ln -s ${pgo}/bin/eval_nixpkgs instrumented/eval_nixpkgs
        ${train "$PWD/instrumented"}
        merge-fdata brix.fdata.* > brix.merged.fdata
        test -s brix.merged.fdata
        llvm-bolt stage/brix -o $out/bin/brix -data=brix.merged.fdata \
          -reorder-blocks=ext-tsp -reorder-functions=cdsort -split-functions \
          -split-all-cold -split-eh -icf=all -use-gnu-stack -dyno-stats \
          2>&1 | tee $out/share/brix-optimization/bolt.log
        # Exercise the rewritten binary, including exceptions and flake paths.
        mkdir -p smoke
        ln -s $out/bin/brix smoke/brix
        ln -s ${pgo}/bin/eval_nixpkgs smoke/eval_nixpkgs
        ${train "$PWD/smoke"}
        test "$($out/bin/brix --store dummy:// eval --json --expr '1 + 2')" = 3
      '';
in
assert lib.assertMsg (
  pkgs.stdenv.buildPlatform == pkgs.stdenv.hostPlatform
) "brix-pgo-bolt requires a native build: training executes the target binary";
pkgs.runCommand "brix-pgo-bolt-${version}"
  {
    nativeBuildInputs = [ pkgs.makeBinaryWrapper ];
    inherit meta;
    passthru = {
      inherit
        unwrapped
        instrumented
        profiles
        pgo
        ;
    };
  }
  ''
    makeBinaryWrapper ${unwrapped}/bin/brix $out/bin/brix \
      --set-default BRIX_DELEGATE_NIX ${delegateNix}
    ln -s ${unwrapped}/share $out/share
  ''
