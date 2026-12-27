{
  pkgs ? import <nixpkgs> { },
}:
pkgs.mkShell {
  packages = with pkgs; [
    curl.dev
    tzf-rs
    dbus
    pkg-config
    rustc
    cargo
    rustfmt
    clippy
    iproute2
    nixfmt
  ];
  LOCUS_CITIES = pkgs.callPackage ./nix/cities.nix { };
  LOCUS_ZONEINFO = "${pkgs.tzdata}/share/zoneinfo";
}
