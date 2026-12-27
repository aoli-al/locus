{
  fetchurl,
  jq,
  runCommand,
  unzip,
}:
let
  # Use the archived GeoNames snapshot, independent of the changing daily dump.
  snapshot = fetchurl {
    url = "https://files.pythonhosted.org/packages/48/c2/52f1b29de8839b4b55cd2641dfd722a6a94953d74fa82514e26084a92318/geonamescache-3.0.2-py3-none-any.whl";
    hash = "sha256-uDDolC8tWMfmh4Lc9N/y/+jEEEo17oge0a1AI87826Q=";
  };
in
runCommand "locus-cities.tsv" { } ''
  set -o pipefail
  ${unzip}/bin/unzip -p ${snapshot} geonamescache/data/cities15000.json |
    ${jq}/bin/jq -r '.[] | [.latitude, .longitude, .timezone] | @tsv' > "$out"
  test -s "$out"
''
