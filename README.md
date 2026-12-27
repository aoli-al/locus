<img src="assets/icon.svg" width="64" height="64" alt="">

# Locus

Locus is a Rust location provider for Linux laptops. It implements the
[GeoClue 2 D-Bus interface](https://www.freedesktop.org/software/geoclue/docs/gdbus-org.freedesktop.GeoClue2.Manager.html)
and supplies coordinates to applications. For automatic timezone changes,
pair it with [automatic-timezoned](https://github.com/maxbrunet/automatic-timezoned).
That daemon maps coordinates to an IANA timezone and asks systemd-timedated to
apply it. Locus has no permission to set the timezone.

When other configured sources can't answer, Locus can fall back to network
timing, inspired by [Roughly Here](https://roughlyhere.com/).
It needs no GPS, Wi-Fi scan, IP geolocation database, or API key. **This is a
regional estimate.** It can be wrong by hundreds of kilometres, especially near
borders or when traffic exits through another region.

## Try it

From the checkout, run a read-only estimate. Add `--verbose` to see the fastest
servers or `--json` to get a report with the decision and candidate timezones.

```sh
nix-shell --run 'cargo run --locked -- --verbose --json'
nix-shell --run 'nix run .'
```

A successful plain run prints one name such as `America/Los_Angeles`. Exit code
2 means the result was inconclusive. Exit code 1 indicates an operational error.
The CLI omits coordinates from its output.

The CLI estimate is a diagnostic. You can test a static location offline with
`nix-shell --run 'cargo run --locked -- --config tests/static.json'`.

## NixOS

Add Locus to your system flake and import its NixOS module. This example
uses HTTPS credentials for GitHub and shares the system's `nixpkgs` input.

```nix
{
  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    locus = {
      url = "git+https://github.com/aoli-al/locus.git";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs = { nixpkgs, locus, ... }: {
    nixosConfigurations.laptop = nixpkgs.lib.nixosSystem {
      system = "x86_64-linux";
      modules = [
        ./configuration.nix
        locus.nixosModules.default
        {
          services.locus.enable = true;
          services.automatic-timezoned.enable = true;
        }
      ];
    };
  };
}
```

Locus provides `org.freedesktop.GeoClue2`. When both services are enabled,
the module connects `automatic-timezoned` to Locus and disables the stock
GeoClue daemon and demo agent. For location only, omit the
`services.automatic-timezoned.enable` line.
