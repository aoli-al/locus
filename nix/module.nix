{
  config,
  lib,
  pkgs,
  ...
}:
let
  cfg = config.services.locus;
  autoZone = config.services.automatic-timezoned.enable;
  sourceArgs = lib.optionalString (cfg.configFile != null) " --config %d/sources.json";
  busName = "org.freedesktop.GeoClue2";
  clients = lib.unique (
    [ "root" ] ++ lib.optional autoZone "automatic-timezoned" ++ cfg.allowedUsers
  );
  clientPolicy = user: ''
    <policy user="${user}">
      <allow send_destination="${busName}" send_type="method_call"/>
      <allow receive_sender="${busName}" receive_type="signal"/>
    </policy>
  '';
  busPolicy = pkgs.writeTextDir "share/dbus-1/system.d/${busName}.conf" ''
    <!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-BUS Bus Configuration 1.0//EN"
      "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
    <busconfig>
      <policy context="default">
        <deny own="${busName}"/>
        <deny send_destination="${busName}"/>
        <deny receive_sender="${busName}" receive_type="signal"/>
      </policy>
      <policy user="locus">
        <allow own="${busName}"/>
      </policy>
      ${lib.concatMapStrings clientPolicy clients}
    </busconfig>
  '';
in
{
  options.services.locus = {
    enable = lib.mkEnableOption "Locus as the GeoClue 2 system location provider";

    package = lib.mkOption {
      type = lib.types.package;
      default = pkgs.callPackage ../default.nix { };
      defaultText = lib.literalExpression "pkgs.callPackage ../default.nix { }";
      description = "The Locus package to run.";
    };

    configFile = lib.mkOption {
      type = lib.types.nullOr (lib.types.strMatching "/[^\n]+");
      default = null;
      example = "/run/secrets/locus.json";
      description = ''
        Absolute path to the ordered JSON provider list. Systemd loads it as
        a credential. Network timing runs after all other listed providers
        and is the only source enabled without a file.
      '';
    };

    allowModemLocation = lib.mkEnableOption ''
      ModemManager location access for Locus.
      The polkit action also allows changing modem location settings
    '';

    allowedUsers = lib.mkOption {
      type = lib.types.listOf (lib.types.strMatching "[A-Za-z_][A-Za-z0-9_.-]*");
      default = [ ];
      example = [ "alice" ];
      description = ''
        Local users whose applications may request location estimates.
        Access applies to all applications running as each listed user.
        Root and the automatic-timezoned service, when enabled, already have access.
      '';
    };
  };

  config = lib.mkIf cfg.enable (
    lib.mkMerge [
      {
        assertions = [
          {
            assertion = !config.services.geoclue2.enable;
            message = "Disable services.geoclue2 before enabling services.locus. Both provide ${busName}.";
          }
        ];
        environment.systemPackages = [ cfg.package ];
        users.groups.locus = { };
        users.users.locus = {
          isSystemUser = true;
          group = "locus";
        };
        services.dbus = {
          enable = true;
          packages = [ busPolicy ];
        };
        security.polkit = lib.mkIf cfg.allowModemLocation {
          enable = true;
          extraConfig = ''
            polkit.addRule(function(action, subject) {
              if (action.id == "org.freedesktop.ModemManager1.Location" && subject.user == "locus") {
                return polkit.Result.YES;
              }
            });
          '';
        };

        systemd.services.locus = {
          description = "Provide Locus location estimates over the GeoClue D-Bus interface";
          wantedBy = [ "multi-user.target" ];
          serviceConfig = {
            Type = "dbus";
            BusName = busName;
            User = "locus";
            ExecStart = "${cfg.package}/bin/locus --geoclue${sourceArgs}";
            Restart = "on-failure";
            RestartSec = "5s";
            LoadCredential = lib.optional (cfg.configFile != null) "sources.json:${cfg.configFile}";
            CapabilityBoundingSet = "";
            NoNewPrivileges = true;
            PrivateDevices = true;
            PrivateTmp = true;
            ProtectClock = true;
            ProtectControlGroups = true;
            ProtectHome = true;
            ProtectKernelModules = true;
            ProtectKernelTunables = true;
            ProtectSystem = "strict";
            RestrictAddressFamilies = [
              "AF_INET"
              "AF_INET6"
              "AF_NETLINK"
              "AF_UNIX"
            ];
          };
        };
      }

      (lib.mkIf autoZone {
        # Keep the upstream daemon, account, sandbox and timedated polkit rule.
        # Locus authorizes clients on the bus without a GeoClue desktop agent.
        services.geoclue2.enable = lib.mkForce false;
        security.polkit.enable = true;
        systemd.services.automatic-timezoned-geoclue-agent.enable = false;
        systemd.services.automatic-timezoned = {
          requires = lib.mkForce [ ];
          after = lib.mkForce [ "locus.service" ];
          # Client objects belong to one provider process. Re-subscribe whenever
          # the provider starts again, including recovery after a crash.
          bindsTo = [ "locus.service" ];
          wantedBy = [ "locus.service" ];
          serviceConfig.Restart = "on-failure";
        };
      })
    ]
  );
}
