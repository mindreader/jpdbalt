# Loopback-only jpdbalt server. Disabled by default; opens no firewall ports.
self:
{ config, lib, pkgs, utils, ... }:

let
  cfg = config.services.jpdbalt;
in
{
  options.services.jpdbalt = {
    enable = lib.mkEnableOption "the jpdbalt loopback dictionary API";

    package = lib.mkOption {
      type = lib.types.package;
      default = self.packages.${pkgs.stdenv.hostPlatform.system}.default;
      defaultText = lib.literalExpression "jpdbalt.packages.\${system}.default";
      description = "Package providing `jpdbalt-server`.";
    };

    sources = lib.mkOption {
      type = lib.types.str;
      example = "/srv/jpdbalt-sources";
      description = ''
        Absolute directory holding the six importer archives, mounted read-only into
        the service. A plain path string is used in place (not copied to the store);
        a `jpdbalt.lib.mkSources` result may be given as "''${...}". The
        `jpdbalt` user must be able to read it.
      '';
    };

    port = lib.mkOption {
      type = lib.types.port;
      default = 7457;
      description = "TCP port on 127.0.0.1. The server never binds other addresses.";
    };
  };

  config = lib.mkIf cfg.enable {
    assertions = [
      { assertion = lib.hasPrefix "/" cfg.sources; message = "services.jpdbalt.sources must be an absolute path"; }
      { assertion = cfg.port > 0; message = "services.jpdbalt.port must be 1-65535"; }
      { assertion = cfg.sources != "/var/lib/jpdbalt" && !lib.hasPrefix "/var/lib/jpdbalt/" cfg.sources;
        message = "services.jpdbalt.sources must be outside the service state directory"; }
    ];

    users.users.jpdbalt = { isSystemUser = true; group = "jpdbalt"; };
    users.groups.jpdbalt = { };

    systemd.services.jpdbalt = {
      description = "jpdbalt loopback dictionary API";
      wantedBy = [ "multi-user.target" ];
      serviceConfig = {
        ExecStart = utils.escapeSystemdExecArgs [
          (lib.getExe' cfg.package "jpdbalt-server")
          "--sources" cfg.sources
          "--cache-dir" "/var/lib/jpdbalt"
          "--port" (toString cfg.port)
        ];
        User = "jpdbalt";
        Group = "jpdbalt";
        StateDirectory = "jpdbalt";
        StateDirectoryMode = "0700";
        UMask = "0077";
        Restart = "on-failure";
        RestartSec = 5;

        # Writable: only the state directory. Sources: read-only bind.
        ProtectSystem = "strict";
        ProtectHome = "tmpfs";
        BindReadOnlyPaths = [ cfg.sources ];
        PrivateTmp = true;
        PrivateDevices = true;

        # Network: IPv4 loopback only, enforced by the kernel as well as the binary.
        RestrictAddressFamilies = [ "AF_INET" ];
        IPAddressDeny = "any";
        IPAddressAllow = "localhost";

        CapabilityBoundingSet = "";
        NoNewPrivileges = true;
        LockPersonality = true;
        MemoryDenyWriteExecute = true;
        ProtectClock = true;
        ProtectControlGroups = true;
        ProtectHostname = true;
        ProtectKernelLogs = true;
        ProtectKernelModules = true;
        ProtectKernelTunables = true;
        ProtectProc = "invisible";
        ProcSubset = "pid";
        RestrictNamespaces = true;
        RestrictRealtime = true;
        RestrictSUIDSGID = true;
        SystemCallArchitectures = "native";
        SystemCallFilter = [ "@system-service" "~@privileged" "~@resources" ];
      };
    };
  };
}
