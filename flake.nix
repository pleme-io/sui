{
  description = "Sui (粋) — Rust-native Nix replacement with API-first design";

  # substrate.rust.workspace dispatches over Cargo.gen.lock (the slim gen delta,
  # reconstructed to the full BuildSpec in pure Nix) — no crate2nix, no Cargo.nix.
  inputs.substrate.url = "github:pleme-io/substrate";

  outputs = { self, substrate, ... }:
    let
      # The binary crate was renamed `sui` → `pleme-io-sui` (crates.io publish);
      # its `[[bin]]` is still `sui`. mkRustToolFlake picks the spec member by
      # CRATE name (`pleme-io-sui`) and derives the tool/overlay name from the
      # crate's default_bin (`sui`), so the overlay stays `pkgs.sui`.
      base = substrate.rust.workspace { src = ./.; member = "pleme-io-sui"; };

      # sui-dockerfile-wrapper's flake_metadata.default_bin is `gha-entrypoint`
      # (its one [[bin]], src/bin/gha-entrypoint.rs) — pass `toolName`
      # explicitly so the exposed package attribute reads as the crate name,
      # not the binary name (consumers run
      # `nix profile install github:pleme-io/sui#sui-dockerfile-wrapper`,
      # never `#gha-entrypoint`). Same `rust.workspace` shape as `base` above,
      # just a different `member`. First consumer:
      # pleme-io/actions/sui-dockerfile-node-cache (replaces its
      # `cargo install --locked sui-dockerfile-wrapper` runtime-install step —
      # fleet rule: no CI action installs a binary imperatively at job time).
      dockerfileWrapper = substrate.rust.workspace {
        src = ./.;
        member = "sui-dockerfile-wrapper";
        toolName = "sui-dockerfile-wrapper";
      };

      # dockerImage-amd64 output for the fleet's `ghcr.io/pleme-io/sui` image
      # (image-release.yml + the super-cache-ci / builder / prewarmer /
      # node-cache charts consume it). The substrate `rust` dispatcher exposes
      # only tool|workspace|library|service|binary — none emits a dockerImage-*,
      # and `service` is crate2nix-based (sui is gen-native). The image builder
      # is the separate raw-import `tool-image-flake.nix`; on that path substrate
      # does NOT pre-bind its inputs, so we thread them from `substrate.inputs`.
      # genBuild=true keeps the gen lockfile-builder path (matches Cargo.gen.lock,
      # no Cargo.nix); Entrypoint = /bin/sui (the tiered CLI); no Dockerfile
      # (Pillar 8, dockerTools.buildLayeredImage). `src = self` carries .inputs.
      imageFlake = (import "${substrate}/lib/build/rust/tool-image-flake.nix" {
        nixpkgs = substrate.inputs.nixpkgs;
        flake-utils = substrate.inputs.flake-utils;
        fenix = substrate.inputs.fenix or null;
      }) {
        toolName = "sui";
        src = self;
        repo = "pleme-io/sui";
        genBuild = true;
        packageName = "pleme-io-sui";
        architectures = [ "amd64" ];
      };

      # The Nix language server. Same `rust.workspace` shape as the wrapper,
      # different member. It exists so `sui-lsp` is INSTALLABLE — an editor
      # spawns it by name off PATH (escriba's ServerRegistry maps `nix` to it),
      # so a crate that only ever builds under `cargo test` is a server nobody
      # can actually run. `toolName` is passed explicitly for the same reason as
      # the wrapper: the exposed attribute must read as the crate name.
      lspServer = substrate.rust.workspace {
        src = ./.;
        member = "sui-lsp";
        toolName = "sui-lsp";
      };

      # porto — the OCI registry server (crate `sui-registry`, `[[bin]] porto`).
      # Installable so a NixOS module can run it natively: serving Nix-built
      # OCI image layouts (Helm charts first) read-only, with tags derived
      # from each layout's index.json. Same `rust.workspace` shape as the
      # other members; `toolName` names the attribute after the binary,
      # because `porto` is what an operator and a module call it.
      portoServer = substrate.rust.workspace {
        src = ./.;
        member = "sui-registry";
        toolName = "porto";
      };

      # Fold one member flake's package into the accumulating set, per system,
      # without clobbering what is already there.
      #
      # This shape was about to be transcribed a THIRD time (image, wrapper,
      # lsp), so it is a function now. The three differ only in which attribute
      # they contribute and over which systems — the image is amd64-only, the
      # two tools build on all four defaults, and folding over each flake's OWN
      # `packages` attribute names is what keeps that difference implicit
      # instead of hardcoded.
      foldMemberPackage = acc: memberFlake: attrName:
        builtins.foldl'
          (a: sys: a // {
            ${sys} = (a.${sys} or { }) // {
              ${attrName} = memberFlake.packages.${sys}.${attrName};
            };
          })
          acc
          (builtins.attrNames memberFlake.packages);

      # base's own crate-build packages are the floor; each member adds exactly
      # one attribute on top and none may clobber another.
      allPackages = builtins.foldl'
        (acc: m: foldMemberPackage acc m.flake m.attr)
        (base.packages or { })
        [
          { flake = imageFlake; attr = "dockerImage-amd64"; }
          { flake = dockerfileWrapper; attr = "sui-dockerfile-wrapper"; }
          { flake = lspServer; attr = "sui-lsp"; }
          { flake = portoServer; attr = "porto"; }
        ];

      githubTransportTests = sys: (substrate.rust.workspace {
        src = ./.;
        member = "pleme-io-sui";
        tests.cargo.runs = [{
          args = [ "-p" "sui-eval" "--lib" ];
          harnessArgs = [
            "ls_remote" "annotated_tag" "a_branch_wins" "the_patterns" "codeload"
            "transport" "last_modified_is" "a_public_input" "a_token_for_another" "a_token_included"
          ];
        }];
      }).checks.${sys}.tests;

      cacheWatchTests = sys: (substrate.rust.workspace {
        src = ./.;
        member = "pleme-io-sui";
        tests.cargo.runs = [{ args = [ "-p" "sui-cache" "--lib" "--test" "watch_memory_bound" ]; }];
      }).checks.${sys}.tests;

      asNixNames = [
        "nix"
        "nix-build"
        "nix-store"
        "nix-env"
        "nix-shell"
        "nix-instantiate"
        "nix-collect-garbage"
        "nix-hash"
        "nix-copy-closure"
        "nix-channel"
        "nix-daemon"
        "nix-prefetch-url"
        "darwin-rebuild"
        "nixos-rebuild"
      ];

      withAsNix = builtins.mapAttrs (
        sys: pkgsOfSys:
        pkgsOfSys
        // {
          sui-as-nix = substrate.inputs.nixpkgs.legacyPackages.${sys}.linkFarm "sui-as-nix" (
            map (n: {
              name = "bin/${n}";
              path = "${pkgsOfSys.sui}/bin/sui";
            }) ([ "sui" ] ++ asNixNames)
          );
        }
      ) allPackages;
    in
    base // {
      packages = withAsNix;
      darwinModules.as-nix = import ./module/darwin-as-nix.nix;

      # The NixOS activation arm, proven in a VM (nix/tests/nixos-switch.nix).
      # Linux only: a nixosTest needs a Linux builder with kvm.
      checks = builtins.foldl'
        (acc: sys: acc // {
          ${sys} = (acc.${sys} or { }) // {
            github-transport = githubTransportTests sys;
            cache-watch = cacheWatchTests sys;
          };
        })
        (builtins.foldl'
        (acc: sys: acc // {
          ${sys} = (acc.${sys} or { }) // {
            nixos-switch = import ./nix/tests/nixos-switch.nix {
              pkgs = substrate.inputs.nixpkgs.legacyPackages.${sys};
              sui = allPackages.${sys}.sui;
            };
          };
        })
        (base.checks or { })
        [ "x86_64-linux" "aarch64-linux" ])
        (builtins.attrNames (base.checks or { }));

      # Re-attached after the bare substrate.rust.workspace migration (b1b9e09)
      # dropped the module trio. `overlays.default` + `packages` are still auto-emitted
      # by the builder; only the modules were lost. The fleet nix repo consumes
      # darwinModules.default (nix/darwinConfigurations + the darwin-developer profile).
      # These module files are plain nix-darwin/NixOS modules ({config,lib,pkgs,…}), so
      # they re-attach arg-free. homeManagerModules.default is intentionally deferred —
      # it needs hmHelpers built from nixpkgs.lib (absent in this bare flake's scope) and
      # nothing in the fleet consumes sui's HM module; restore it if a consumer appears.
      darwinModules.default = import ./module/darwin.nix;
      darwinModules.nix-wrap = import ./module/nix-wrap.nix;
      nixosModules.default = import ./module/nixos.nix;
      nixosModules.default-as-nix = import ./module/nixos-as-nix.nix;
    };
}
