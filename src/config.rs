use std::{
    collections::HashMap,
    net::{IpAddr, Ipv4Addr},
    path::PathBuf,
};

use ipnet::IpNet;
use serde::{Deserialize, Deserializer};

#[derive(Debug, Deserialize)]
pub(crate) struct Config {
    pub(crate) roms_path: PathBuf,
    pub(crate) saves_path: PathBuf,
    /// Path to an EmulatorJS `data/` directory (contains `loader.js`).
    pub(crate) emulatorjs_path: PathBuf,
    /// IP address to listen on. Defaults to all IPv4 interfaces (`0.0.0.0`)
    /// so existing Docker setups keep working; use `127.0.0.1` behind a
    /// reverse proxy on the same host.
    #[serde(default = "default_address")]
    pub(crate) address: IpAddr,
    #[serde(default = "default_port")]
    pub(crate) port: u16,
    /// External base URL, e.g. `https://roms.example.com`. Required for OIDC
    /// (the redirect URI is derived from it). An `https://` URL also marks the
    /// session cookie `Secure` and pins the expected `Origin` for CSRF checks.
    #[serde(default)]
    pub(crate) public_url: Option<String>,
    /// Reverse proxies whose `X-Forwarded-For` / `X-Forwarded-Proto` headers
    /// are trusted (IPs or CIDRs). Empty means forwarded headers are ignored
    /// and the TCP peer address is used for login rate limiting.
    #[serde(default, deserialize_with = "deserialize_ip_nets")]
    pub(crate) trusted_proxies: Vec<IpNet>,
    #[serde(default)]
    pub(crate) default_options: Options,
    #[serde(default)]
    pub(crate) users: HashMap<String, UserConfig>,
    #[serde(default)]
    pub(crate) system_mappings: HashMap<String, String>,
    #[serde(default)]
    pub(crate) oidc: Option<OidcConfig>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct OidcConfig {
    /// Issuer URL; discovery is fetched from
    /// `<issuer>/.well-known/openid-configuration`.
    pub(crate) issuer: String,
    pub(crate) client_id: String,
    /// File containing the client secret (never put the secret in config).
    pub(crate) client_secret_file: PathBuf,
    /// Shown on the login button as "Sign in with <display_name>".
    #[serde(default = "default_oidc_display_name")]
    pub(crate) display_name: String,
    /// Requested scopes. `openid` is always added; `groups` is added when
    /// `allowed_groups` is set.
    #[serde(default = "default_oidc_scopes")]
    pub(crate) scopes: Vec<String>,
    /// ID token / userinfo claim holding the BARP username.
    #[serde(default = "default_username_claim")]
    pub(crate) username_claim: String,
    /// Claim holding the user's groups (array of strings).
    #[serde(default = "default_groups_claim")]
    pub(crate) groups_claim: String,
    /// If non-empty, OIDC logins must be in at least one of these groups.
    /// Entries without `@` also match `name@domain` style group claims.
    #[serde(default)]
    pub(crate) allowed_groups: Vec<String>,
    /// Allow OIDC users that are not listed in `users`. They get
    /// `default_options` and their own save folder.
    #[serde(default)]
    pub(crate) auto_create_users: bool,
}

impl OidcConfig {
    pub(crate) fn effective_scopes(&self) -> Vec<String> {
        let mut scopes = vec!["openid".to_string()];
        for scope in &self.scopes {
            if !scopes.contains(scope) {
                scopes.push(scope.clone());
            }
        }
        if !self.allowed_groups.is_empty() && !scopes.iter().any(|scope| scope == "groups") {
            scopes.push("groups".to_string());
        }
        scopes
    }
}

fn deserialize_ip_nets<'de, D>(deserializer: D) -> Result<Vec<IpNet>, D::Error>
where
    D: Deserializer<'de>,
{
    let raw = Vec::<String>::deserialize(deserializer)?;
    raw.iter()
        .map(|entry| parse_ip_net(entry).map_err(serde::de::Error::custom))
        .collect()
}

pub(crate) fn parse_ip_net(entry: &str) -> Result<IpNet, String> {
    let entry = entry.trim();
    entry
        .parse::<IpNet>()
        .or_else(|_| entry.parse::<IpAddr>().map(IpNet::from))
        .map_err(|_| format!("invalid IP address or CIDR {entry:?}"))
}

#[derive(Debug, Clone, Deserialize, Default)]
pub(crate) struct Options {
    /// EmulatorJS shader setting. Use `"disabled"` or a built-in shader name
    /// such as `"crt-mattias.glslp"` / `"2xScaleHQ.glslp"` / `"bicubic"`.
    #[serde(default)]
    pub(crate) shader: Option<String>,
    /// Browser upscale filtering for the game canvas. `false` keeps pixels
    /// crisp; `true` allows smooth bilinear scaling.
    #[serde(default)]
    pub(crate) smooth: Option<bool>,
    /// Integer-scale the player canvas (RetroArch `video_scale_integer` + CSS).
    #[serde(default)]
    pub(crate) integer_scale: Option<bool>,
    /// Force the NES Four Score on so players 3 and 4 are always connected.
    /// fceumm otherwise enables it only for games in its CRC database, which
    /// misses homebrew. NES only; other systems ignore it.
    #[serde(default)]
    pub(crate) four_score: Option<bool>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct UserConfig {
    /// Inline Argon2 PHC string. Mutually exclusive with `password_hash_file`.
    #[serde(default)]
    pub(crate) password_hash: Option<String>,
    /// Path to a file containing an Argon2 PHC string. Mutually exclusive with
    /// `password_hash`. Prefer this for deployments (agenix/sops).
    #[serde(default)]
    pub(crate) password_hash_file: Option<PathBuf>,
    #[serde(default)]
    pub(crate) option_overrides: Options,
}

/// Where a user's password hash comes from after validating exclusivity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PasswordHashSource {
    Inline(String),
    File(PathBuf),
    /// No password: the user can only sign in through OIDC.
    None,
}

impl UserConfig {
    pub(crate) fn password_hash_source(
        &self,
        username: &str,
        oidc_enabled: bool,
    ) -> anyhow::Result<PasswordHashSource> {
        match (&self.password_hash, &self.password_hash_file) {
            (Some(hash), None) => Ok(PasswordHashSource::Inline(hash.trim().to_owned())),
            (None, Some(path)) => Ok(PasswordHashSource::File(path.clone())),
            (Some(_), Some(_)) => anyhow::bail!(
                "user {username} must set only one of password_hash or password_hash_file"
            ),
            (None, None) if oidc_enabled => Ok(PasswordHashSource::None),
            (None, None) => anyhow::bail!(
                "user {username} must set password_hash or password_hash_file (or enable oidc)"
            ),
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct EffectiveOptions {
    pub(crate) shader: String,
    pub(crate) smooth: bool,
    pub(crate) integer_scale: bool,
    pub(crate) four_score: bool,
}

pub(crate) fn effective_options(defaults: &Options, overrides: &Options) -> EffectiveOptions {
    EffectiveOptions {
        // EmulatorJS defaults to shaders disabled; its RetroArch cfg also
        // forces video_smooth=false, so crisp pixels are the natural default.
        shader: overrides
            .shader
            .clone()
            .or_else(|| defaults.shader.clone())
            .unwrap_or_else(|| "disabled".to_string()),
        smooth: overrides.smooth.or(defaults.smooth).unwrap_or(false),
        integer_scale: overrides
            .integer_scale
            .or(defaults.integer_scale)
            .unwrap_or(false),
        four_score: overrides
            .four_score
            .or(defaults.four_score)
            .unwrap_or(false),
    }
}

fn default_port() -> u16 {
    3000
}

fn default_address() -> IpAddr {
    IpAddr::V4(Ipv4Addr::UNSPECIFIED)
}

fn default_oidc_display_name() -> String {
    "SSO".to_string()
}

fn default_oidc_scopes() -> Vec<String> {
    vec!["openid".to_string(), "profile".to_string()]
}

fn default_username_claim() -> String {
    "preferred_username".to_string()
}

fn default_groups_claim() -> String {
    "groups".to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn resolves_partial_option_overrides() {
        let defaults = Options {
            shader: Some("disabled".into()),
            smooth: Some(false),
            integer_scale: Some(false),
            four_score: Some(true),
        };
        let overrides = Options {
            shader: None,
            smooth: Some(true),
            integer_scale: None,
            four_score: None,
        };
        let effective = effective_options(&defaults, &overrides);
        assert_eq!(effective.shader, "disabled");
        assert!(effective.smooth);
        assert!(!effective.integer_scale);
        assert!(effective.four_score);
    }

    #[test]
    fn password_hash_source_requires_exactly_one() {
        let inline = UserConfig {
            password_hash: Some(" $argon2id$v=19$m=8,t=1,p=1$c2FsdHNhbHQ$hash ".into()),
            password_hash_file: None,
            option_overrides: Options::default(),
        };
        assert_eq!(
            inline.password_hash_source("player", false).unwrap(),
            PasswordHashSource::Inline("$argon2id$v=19$m=8,t=1,p=1$c2FsdHNhbHQ$hash".into())
        );

        let file = UserConfig {
            password_hash: None,
            password_hash_file: Some(PathBuf::from("./secrets/player.hash")),
            option_overrides: Options::default(),
        };
        assert_eq!(
            file.password_hash_source("player", false).unwrap(),
            PasswordHashSource::File(PathBuf::from("./secrets/player.hash"))
        );

        let both = UserConfig {
            password_hash: Some("$argon2id$…".into()),
            password_hash_file: Some(PathBuf::from("./secrets/player.hash")),
            option_overrides: Options::default(),
        };
        assert!(both.password_hash_source("player", true).is_err());

        let neither = UserConfig {
            password_hash: None,
            password_hash_file: None,
            option_overrides: Options::default(),
        };
        assert!(neither.password_hash_source("player", false).is_err());
        assert_eq!(
            neither.password_hash_source("player", true).unwrap(),
            PasswordHashSource::None
        );
    }
}

#[cfg(test)]
mod parse_tests {
    use super::*;

    const MINIMAL: &str = r#"{
        "roms_path": "./roms",
        "saves_path": "./saves",
        "emulatorjs_path": "./emulatorjs"
    }"#;

    #[test]
    fn address_defaults_to_all_ipv4_interfaces() {
        let config: Config = serde_json::from_str(MINIMAL).unwrap();
        assert_eq!(config.address, IpAddr::V4(Ipv4Addr::UNSPECIFIED));
        assert_eq!(config.port, 3000);
        assert!(config.trusted_proxies.is_empty());
        assert!(config.oidc.is_none());
    }

    #[test]
    fn parses_listen_address_and_trusted_proxies() {
        let config: Config = serde_json::from_str(
            r#"{
                "roms_path": "./roms",
                "saves_path": "./saves",
                "emulatorjs_path": "./emulatorjs",
                "address": "::1",
                "port": 3251,
                "trusted_proxies": ["127.0.0.1", "10.0.0.0/8", "::1"]
            }"#,
        )
        .unwrap();
        assert_eq!(config.address, "::1".parse::<IpAddr>().unwrap());
        assert_eq!(config.port, 3251);
        assert_eq!(
            config.trusted_proxies,
            vec![
                "127.0.0.1/32".parse::<IpNet>().unwrap(),
                "10.0.0.0/8".parse().unwrap(),
                "::1/128".parse().unwrap(),
            ]
        );
    }

    #[test]
    fn rejects_bad_address_and_proxy_entries() {
        let bad_address = MINIMAL.replace('}', r#", "address": "localhost"}"#);
        assert!(serde_json::from_str::<Config>(&bad_address).is_err());
        let bad_proxy = MINIMAL.replace('}', r#", "trusted_proxies": ["nginx"]}"#);
        assert!(serde_json::from_str::<Config>(&bad_proxy).is_err());
    }

    #[test]
    fn oidc_defaults_and_scopes() {
        let config: Config = serde_json::from_str(&MINIMAL.replace(
            '}',
            r#", "oidc": {
                "issuer": "https://auth.example.com/oauth2/openid/barp",
                "client_id": "barp",
                "client_secret_file": "/run/credentials/barp.service/oidc-client-secret",
                "scopes": ["profile"],
                "allowed_groups": ["barp_users"]
            }}"#,
        ))
        .unwrap();
        let oidc = config.oidc.unwrap();
        assert_eq!(oidc.display_name, "SSO");
        assert_eq!(oidc.username_claim, "preferred_username");
        assert_eq!(oidc.groups_claim, "groups");
        assert!(!oidc.auto_create_users);
        assert_eq!(oidc.effective_scopes(), vec!["openid", "profile", "groups"]);
    }
}
