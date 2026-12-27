{ pkgs }:
let
  inherit (pkgs) lib;
  rows = lib.drop 1 (
    lib.splitString "\n" (lib.removeSuffix "\n" (builtins.readFile ../data/landmarks.csv))
  );
  landmarks = map (row: builtins.head (lib.splitString "," row)) rows;
  demo = "${pkgs.geoclue2-with-demo-agent}/libexec/geoclue-2.0/demos/where-am-i";
in
pkgs.testers.runNixOSTest {
  name = "locus";

  nodes.standalone = {
    imports = [ ./module.nix ];
    time.timeZone = "Europe/London";
    services.locus = {
      enable = true;
      configFile = toString (
        pkgs.writeText "static.json" (
          builtins.toJSON [
            {
              type = "static";
              path = "${../tests/geolocation}";
            }
          ]
        )
      );
    };
  };

  nodes.machine = {
    imports = [ ./module.nix ];
    # Simulate a captive portal. No probe should leave the VM.
    networking.hosts."127.0.0.1" = landmarks;
    users.users.traveler.isNormalUser = true;
    users.users.guest.isNormalUser = true;
    systemd.tmpfiles.rules = [ "L /etc/localtime - - - - /etc/zoneinfo/America/Los_Angeles" ];
    services.automatic-timezoned.enable = true;
    services.locus = {
      enable = true;
      allowedUsers = [ "traveler" ];
      configFile = toString (
        pkgs.writeText "providers.json" (
          builtins.toJSON [
            {
              type = "static";
              path = "/run/geolocation";
            }
            { type = "latency"; }
          ]
        )
      );
    };
  };

  testScript = ''
    from datetime import timedelta

    start_all()
    zone = "timedatectl show --property=Timezone --value"
    with subtest("A standalone provider leaves the fixed timezone alone"):
        standalone.wait_for_unit("locus.service")
        standalone.fail("systemctl is-active automatic-timezoned.service geoclue.service")
        result = standalone.succeed("${demo} -a 8 -t 2")
        assert "Locus (static)" in result and "35.680" in result, result
        assert standalone.succeed(zone).strip() == "Europe/London"

    machine.wait_for_unit("locus.service")
    machine.wait_for_unit("automatic-timezoned.service")
    manager = "org.freedesktop.GeoClue2 /org/freedesktop/GeoClue2/Manager org.freedesktop.GeoClue2.Manager"
    in_use = f"busctl get-property {manager} InUse | grep -Fx 'b true'"
    timeout = timedelta(seconds=40)

    with subtest("Only the real automatic-timezoned client manages the timezone"):
        machine.wait_until_succeeds(in_use, timeout=timeout)
        machine.fail("systemctl is-active geoclue.service automatic-timezoned-geoclue-agent.service locus.timer")
        machine.fail("runuser -u locus -- timedatectl --no-ask-password set-timezone Europe/London")
        assert machine.succeed(zone).strip() == "America/Los_Angeles"
        machine.fail("runuser -u guest -- busctl call " + manager + " GetClient")
        machine.succeed("runuser -u traveler -- busctl call " + manager + " GetClient")

    with subtest("A client reconnects after Locus restarts and gets a location"):
        machine.succeed("printf '35.68\\n139.69\\n100\\n27\\n' > /run/geolocation")
        machine.succeed("systemctl restart locus.service")
        machine.wait_until_succeeds(in_use, timeout=timeout)
        machine.wait_until_succeeds(f"{zone} | grep -Fx Asia/Tokyo", timeout=timeout)
        result = machine.succeed("runuser -u traveler -- ${demo} -a 8 -t 2")
        assert "Locus (static)" in result and "35.680" in result, result

    with subtest("The same subscription handles travel"):
        machine.succeed("printf '40.71\\n-74.01\\n15\\n27\\n' > /run/geolocation")
        machine.wait_until_succeeds(f"{zone} | grep -Fx America/New_York", timeout=timeout)

    with subtest("A provider crash restores the subscription"):
        machine.succeed("systemctl kill --signal=SIGKILL locus.service")
        machine.succeed("printf '51.51\\n-0.13\\n10\\n25\\n' > /run/geolocation")
        machine.wait_until_succeeds(f"{zone} | grep -Fx Europe/London", timeout=timeout)
  '';
}
