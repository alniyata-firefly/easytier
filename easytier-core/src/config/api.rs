//! Portable conversion between the shared TOML model and management schema.

use super::toml::TomlConfig;
use easytier_proto::api::manage::NetworkConfig;
#[cfg(test)]
use {super::toml::ConfigLoader as _, easytier_proto::api::manage};

pub fn network_config_from_toml(config: &TomlConfig) -> NetworkConfig {
    use super::api_input::NetworkConfigExt;
    NetworkConfig::new_from_config(config).expect("projection of a parsed config is infallible")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::toml::ManagedCredentialConfig;

    #[test]
    fn prefer_ipv6_api_projection_matches_toml_policy() {
        for value in [false, true] {
            let config = TomlConfig::default();
            let mut flags = config.get_flags();
            flags.prefer_ipv6 = value;
            config.set_flags(flags);
            assert_eq!(network_config_from_toml(&config).prefer_ipv6, Some(value));
        }
    }

    #[test]
    fn includes_managed_credentials() {
        let config = TomlConfig::default();
        config.set_managed_credentials(vec![ManagedCredentialConfig {
            credential_id: "managed-a".to_owned(),
            credential_secret: "credential-secret".to_owned(),
            groups: vec!["ops".to_owned()],
            allow_relay: true,
            allowed_proxy_cidrs: vec!["10.0.0.0/24".to_owned()],
            expiry_unix: 2_000_000_000,
            reusable: false,
        }]);

        let projected = network_config_from_toml(&config);

        assert_eq!(
            projected.managed_credentials,
            vec![manage::ManagedCredentialConfig {
                credential_id: "managed-a".to_owned(),
                credential_secret: "credential-secret".to_owned(),
                groups: vec!["ops".to_owned()],
                allow_relay: true,
                allowed_proxy_cidrs: vec!["10.0.0.0/24".to_owned()],
                expiry_unix: 2_000_000_000,
                reusable: Some(false),
            }]
        );
    }
}
