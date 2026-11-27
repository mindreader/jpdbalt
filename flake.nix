{
  description = "jpdbalt: local Japanese dictionary CLI and loopback JSON server";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/6510408d147d8c5e6d76043e899e9251756f6a75";

  outputs = { self, nixpkgs }:
    let
      systems = [ "x86_64-linux" "aarch64-linux" ];
      forAll = f: nixpkgs.lib.genAttrs systems (s: f nixpkgs.legacyPackages.${s});
      sourcesFor = pkgs: pkgs.callPackage ./nix/sources.nix { };
    in {
      packages = forAll (pkgs: rec {
        jpdbalt = pkgs.callPackage ./nix/package.nix { };
        default = jpdbalt;
        # The four openly licensed archives only; JPDB must be supplied locally.
        open-sources = (sourcesFor pkgs).open;
      });

      # Complete six-file importer input from a local directory, hash-checked:
      #   jpdbalt.lib.mkSources pkgs "/srv/jpdbalt-sources"
      lib.mkSources = pkgs: dir: (sourcesFor pkgs).fromDir dir;

      nixosModules.default = import ./nix/module.nix self;

      checks = forAll (pkgs:
        let
          eval = modules: (nixpkgs.lib.nixosSystem {
            inherit (pkgs.stdenv.hostPlatform) system;
            modules = [ self.nixosModules.default { system.stateVersion = "25.05"; boot.isContainer = true; } ] ++ modules;
          }).config;
          off = eval [ ];
          on = eval [ { services.jpdbalt = { enable = true; sources = "/srv/jpdbalt-sources"; port = 7460; }; } ];
          svc = on.systemd.services.jpdbalt.serviceConfig;
          expect = cond: msg: if cond then true else throw "module check failed: ${msg}";
        in {
          package = self.packages.${pkgs.stdenv.hostPlatform.system}.default;
          module = assert expect (!(off.systemd.services ? jpdbalt)) "service present while disabled";
            assert expect (on.networking.firewall.allowedTCPPorts == off.networking.firewall.allowedTCPPorts) "firewall changed";
            assert expect (svc.StateDirectory == "jpdbalt" && svc.ProtectSystem == "strict") "state/write restrictions";
            assert expect (svc.BindReadOnlyPaths == [ "/srv/jpdbalt-sources" ]) "sources not read-only";
            assert expect (svc.IPAddressDeny == "any") "network not restricted";
            pkgs.writeText "jpdbalt-module-check" svc.ExecStart;
        });

      devShells = forAll (pkgs: {
        default = pkgs.mkShell {
          packages = [ pkgs.cargo pkgs.rustc pkgs.clippy pkgs.rustfmt pkgs.sqlite ];
        };
      });
    };
}
