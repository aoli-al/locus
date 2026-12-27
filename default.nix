{
  lib,
  rustPlatform,
  callPackage,
  makeWrapper,
  dbus,
  curl,
  tzf-rs,
  pkg-config,
  iproute2,
  tzdata,
}:
rustPlatform.buildRustPackage {
  pname = "locus";
  version = "0.1.0";
  src = lib.fileset.toSource {
    root = ./.;
    fileset = lib.fileset.unions [
      ./Cargo.toml
      ./Cargo.lock
      ./src
      ./tests
      ./data
    ];
  };
  cargoLock.lockFile = ./Cargo.lock;
  env = {
    LOCUS_CITIES = callPackage ./nix/cities.nix { };
    LOCUS_ZONEINFO = "${tzdata}/share/zoneinfo";
  };
  nativeBuildInputs = [
    makeWrapper
    pkg-config
  ];
  buildInputs = [
    dbus
    curl
  ];
  nativeCheckInputs = [
    dbus
    tzf-rs
  ];
  postInstall = ''
    wrapProgram "$out/bin/locus" --prefix PATH : ${
      lib.makeBinPath [
        tzf-rs
        iproute2
      ]
    }
  '';
  meta = {
    description = "GeoClue-compatible location provider with a network latency fallback";
    mainProgram = "locus";
    platforms = lib.platforms.linux;
  };
}
