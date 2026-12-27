{
  description = "Locus – GeoClue-compatible location provider with a network latency fallback";
  inputs.nixpkgs.url = "github:nixos/nixpkgs/nixos-unstable";

  outputs =
    { self, nixpkgs }:
    let
      forLinux = nixpkgs.lib.genAttrs [
        "x86_64-linux"
        "aarch64-linux"
      ];
    in
    {
      packages = forLinux (system: {
        default = nixpkgs.legacyPackages.${system}.callPackage ./default.nix { };
      });
      devShells = forLinux (system: {
        default = import ./shell.nix { pkgs = nixpkgs.legacyPackages.${system}; };
      });
      checks = forLinux (system: {
        inherit (self.packages.${system}) default;
        service = import ./nix/test.nix { pkgs = nixpkgs.legacyPackages.${system}; };
      });
      nixosModules.default = import ./nix/module.nix;
    };
}
