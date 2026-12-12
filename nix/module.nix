{
  config,
  lib,
  pkgs,
  ...
}:

let
  inherit (lib)
    mkEnableOption
    mkIf
    mkOption
    mkPackageOption
    types
    ;

  cfg = config.services.barp;

  playerOptionsType = types.submodule {
    options = {
      shader = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = "EmulatorJS shader setting, such as `disabled` or `crt-mattias.glslp`.";
      };
      smooth = mkOption {
        type = types.nullOr types.bool;
        default = null;
        description = "Whether to use smooth browser upscaling for the game canvas.";
      };
      integerScale = mkOption {
        type = types.nullOr types.bool;
        default = null;
        description = "Whether to size the canvas to an integer multiple of native resolution.";
      };
      fourScore = mkOption {
        type = types.nullOr types.bool;
        default = null;
        description = ''
          Whether to force the NES Four Score on, connecting players 3 and 4 in
          every NES game. Without it the core only enables the adapter for games
          in its CRC database, so homebrew such as Micro Mages stays 2-player.
          Ignored by every other system.
        '';
      };
    };
  };

  toJsonOptions = opts: lib.filterAttrs (_: value: value != null) {
    inherit (opts) shader smooth;
    integer_scale = opts.integerScale;
    four_score = opts.fourScore;
  };

  # Secret files are handed over with systemd credentials: PID 1 reads them
  # (so they can stay root-only, e.g. agenix) and exposes a private copy to
  # the DynamicUser under /run/credentials/barp.service.
  credentialsDir = "/run/credentials/barp.service";
  passwordCredential = username: "password-hash-${username}";
  oidcSecretCredential = "oidc-client-secret";

  settings = {
    roms_path = toString cfg.romsPath;
    saves_path = toString cfg.savesPath;
    emulatorjs_path = toString cfg.emulatorjsPackage;
    address = cfg.address;
    port = cfg.port;
    trusted_proxies = cfg.trustedProxies;
    default_options = toJsonOptions cfg.defaultOptions;
    system_mappings = cfg.systemMappings;
    users = lib.mapAttrs (
      username: user:
      lib.filterAttrs (_: value: value != null) {
        password_hash = user.passwordHash;
        password_hash_file =
          if user.passwordHashFile == null then null else "${credentialsDir}/${passwordCredential username}";
        option_overrides = toJsonOptions user.optionOverrides;
      }
    ) cfg.users;
  }
  // lib.optionalAttrs (cfg.publicUrl != null) { public_url = cfg.publicUrl; }
  // lib.optionalAttrs cfg.oidc.enable {
    oidc = {
      inherit (cfg.oidc) issuer scopes;
      client_id = cfg.oidc.clientId;
      client_secret_file = "${credentialsDir}/${oidcSecretCredential}";
      display_name = cfg.oidc.displayName;
      username_claim = cfg.oidc.usernameClaim;
      groups_claim = cfg.oidc.groupsClaim;
      allowed_groups = cfg.oidc.allowedGroups;
      auto_create_users = cfg.oidc.autoCreateUsers;
    };
  };

  configFile = pkgs.writeText "barp.json" (builtins.toJSON settings);

  credentials =
    lib.mapAttrsToList (
      username: user: "${passwordCredential username}:${toString user.passwordHashFile}"
    ) (lib.filterAttrs (_: user: user.passwordHashFile != null) cfg.users)
    ++ lib.optional cfg.oidc.enable "${oidcSecretCredential}:${toString cfg.oidc.clientSecretFile}";

  userPasswordAssertions = lib.mapAttrsToList (username: user: {
    assertion =
      !(user.passwordHash != null && user.passwordHashFile != null)
      && (cfg.oidc.enable || user.passwordHash != null || user.passwordHashFile != null);
    message = ''
      services.barp.users.${username} must set exactly one of passwordHash or
      passwordHashFile (or neither, for an OIDC-only user when
      services.barp.oidc.enable is true).
    '';
  }) cfg.users;

  usernameAssertions = lib.mapAttrsToList (username: _: {
    assertion = builtins.match "[A-Za-z0-9._-]+" username != null && !(lib.hasPrefix "." username);
    message = ''
      services.barp.users.${username}: usernames may only contain letters,
      digits, '.', '_' and '-', and must not start with '.'.
    '';
  }) cfg.users;
in
{
  options.services.barp = {
    enable = mkEnableOption "BARP (Boring Ahh ROM Player)";

    package = mkPackageOption pkgs "barp" { };

    emulatorjsPackage = mkPackageOption pkgs "barp-emulatorjs" { };

    romsPath = mkOption {
      type = types.path;
      example = "/var/lib/roms";
      description = "Directory containing ROM folders. Mounted read-only into the service.";
    };

    savesPath = mkOption {
      type = types.path;
      default = "/var/lib/barp/saves";
      description = "Directory for per-user save data.";
    };

    address = mkOption {
      type = types.str;
      default = if cfg.openFirewall then "0.0.0.0" else "127.0.0.1";
      defaultText = lib.literalExpression ''if openFirewall then "0.0.0.0" else "127.0.0.1"'';
      example = "::";
      description = ''
        IP address to listen on. Defaults to loopback, which is what you want
        behind a reverse proxy on the same host; with `openFirewall` it
        defaults to all IPv4 interfaces. Use `"::"` for IPv4 + IPv6.
      '';
    };

    port = mkOption {
      type = types.port;
      default = 3000;
      description = "TCP port for the BARP HTTP server.";
    };

    publicUrl = mkOption {
      type = types.nullOr types.str;
      default = null;
      example = "https://roms.example.com";
      description = ''
        External origin BARP is reached at (no path). Required for OIDC: the
        redirect URI is `<publicUrl>/auth/oidc/callback`. An `https://` URL
        also marks the session cookie `Secure` and is used to reject
        cross-site form posts.
      '';
    };

    trustedProxies = mkOption {
      type = types.listOf types.str;
      default = [
        "127.0.0.1"
        "::1"
      ];
      description = ''
        Reverse proxies (IPs or CIDRs) whose `X-Forwarded-For` /
        `X-Forwarded-Proto` headers BARP believes. Used for per-client login
        rate limiting. Requests from other peers have these headers ignored.
      '';
    };

    oidc = {
      enable = mkEnableOption "OpenID Connect login (e.g. Kanidm)";

      issuer = mkOption {
        type = types.str;
        example = "https://idm.example.com/oauth2/openid/barp";
        description = ''
          OIDC issuer URL. Discovery is read from
          `<issuer>/.well-known/openid-configuration`.
        '';
      };

      clientId = mkOption {
        type = types.str;
        default = "barp";
        description = "OAuth2 client ID.";
      };

      clientSecretFile = mkOption {
        type = types.path;
        example = "/run/agenix/barp-oidc-secret";
        description = ''
          File containing the OAuth2 client secret. Passed to the service with
          systemd `LoadCredential`, so it can be readable by root only.
        '';
      };

      displayName = mkOption {
        type = types.str;
        default = "SSO";
        example = "Kanidm";
        description = ''Login button text: "Sign in with <displayName>".'';
      };

      scopes = mkOption {
        type = types.listOf types.str;
        default = [
          "openid"
          "profile"
        ];
        description = ''
          Scopes to request. `openid` is always included and `groups` is added
          automatically when `allowedGroups` is set.
        '';
      };

      usernameClaim = mkOption {
        type = types.str;
        default = "preferred_username";
        description = "Claim mapped to the BARP username.";
      };

      groupsClaim = mkOption {
        type = types.str;
        default = "groups";
        description = "Claim holding the user's groups.";
      };

      allowedGroups = mkOption {
        type = types.listOf types.str;
        default = [ ];
        example = [ "barp_users" ];
        description = ''
          If non-empty, only members of at least one of these groups may sign
          in through OIDC. A name without `@` also matches Kanidm's
          `name@domain` group claims.
        '';
      };

      autoCreateUsers = mkOption {
        type = types.bool;
        default = false;
        description = ''
          Let OIDC users that are not listed in `services.barp.users` sign in
          (with `defaultOptions` and their own save folder). When false, the
          OIDC username must match a configured user. Pair this with
          `allowedGroups`.
        '';
      };
    };

    openFirewall = mkOption {
      type = types.bool;
      default = false;
      description = "Whether to open `services.barp.port` in the firewall.";
    };

    defaultOptions = mkOption {
      type = playerOptionsType;
      default = {
        shader = "disabled";
        smooth = false;
        integerScale = false;
        fourScore = false;
      };
      description = "Default player options applied before per-user overrides.";
    };

    systemMappings = mkOption {
      type = types.attrsOf types.str;
      default = { };
      example = {
        my-ps1-games = "psx";
        accurate-ps1 = "mednafen_psx_hw";
      };
      description = ''
        Map top-level ROM folder names to EmulatorJS system names or concrete
        core names. These override built-in folder aliases.
      '';
    };

    users = mkOption {
      type = types.attrsOf (
        types.submodule (
          { ... }:
          {
            options = {
              passwordHash = mkOption {
                type = types.nullOr types.str;
                default = null;
                description = ''
                  Inline Argon2 PHC password hash (Argon2id recommended).
                  Mutually exclusive with `passwordHashFile`.

                  Discouraged for production: the hash is written into the
                  world-readable Nix store. Prefer `passwordHashFile` with
                  agenix/sops for real deployments.
                '';
              };
              passwordHashFile = mkOption {
                type = types.nullOr types.path;
                default = null;
                description = ''
                  Path to a file containing an Argon2 PHC password hash
                  (Argon2id recommended). Mutually exclusive with
                  `passwordHash`. Prefer this for production so hashes stay
                  out of the Nix store. Passed to the service with systemd
                  `LoadCredential`, so the file may be readable by root only.
                  See the README for argon2 CLI / argon2.online generator
                  settings.

                  Leave both this and `passwordHash` unset for an OIDC-only
                  user (requires `services.barp.oidc.enable`).
                '';
              };
              optionOverrides = mkOption {
                type = playerOptionsType;
                default = { };
                description = "Per-user display option overrides.";
              };
            };
          }
        )
      );
      default = { };
      description = "BARP users keyed by username.";
    };
  };

  config = mkIf cfg.enable {
    assertions = [
      {
        assertion = cfg.users != { } || (cfg.oidc.enable && cfg.oidc.autoCreateUsers);
        message = "services.barp.users must declare at least one user.";
      }
      {
        assertion = cfg.oidc.enable -> cfg.publicUrl != null;
        message = "services.barp.publicUrl is required when services.barp.oidc.enable is true.";
      }
    ]
    ++ userPasswordAssertions
    ++ usernameAssertions;

    networking.firewall.allowedTCPPorts = mkIf cfg.openFirewall [ cfg.port ];

    systemd.services.barp = {
      description = "BARP (Boring Ahh ROM Player)";
      wantedBy = [ "multi-user.target" ];
      after = [ "network.target" ];

      serviceConfig = {
        ExecStart = "${lib.getExe cfg.package} --config ${configFile}";
        Restart = "on-failure";
        LoadCredential = credentials;

        DynamicUser = true;
        StateDirectory = "barp";
        UMask = "0077";

        NoNewPrivileges = true;
        PrivateTmp = true;
        PrivateDevices = true;
        ProtectHome = true;
        ProtectSystem = "strict";
        ProtectClock = true;
        ProtectHostname = true;
        ProtectKernelLogs = true;
        ProtectKernelTunables = true;
        ProtectKernelModules = true;
        ProtectControlGroups = true;
        ProtectProc = "invisible";
        RestrictNamespaces = true;
        RestrictRealtime = true;
        RestrictSUIDSGID = true;
        # AF_INET/AF_INET6 also carry outbound OIDC requests to the issuer.
        RestrictAddressFamilies = [
          "AF_UNIX"
          "AF_INET"
          "AF_INET6"
        ];
        LockPersonality = true;
        MemoryDenyWriteExecute = true;
        SystemCallArchitectures = "native";
        CapabilityBoundingSet = "";

        ReadOnlyPaths = [
          cfg.romsPath
          cfg.emulatorjsPackage
        ];
        ReadWritePaths = [ cfg.savesPath ];
      };
    };
  };
}
