use std::{
    collections::{HashMap, HashSet},
    net::Ipv4Addr,
};

use easytier::{
    common::config::{NetworkConfig, NetworkConfigExt, NetworkingMethod},
    proto::{
        acl::{Acl, AclV1, Action, Chain, ChainType, GroupInfo, Protocol, Rule},
        api::manage::ManagedCredentialConfig,
        common::SecureModeConfig,
    },
};
use easytier_core::{
    config::runtime::CoreInstanceRuntimeConfig, connectivity::manual::validate_manual_url,
    gateway::vpn_portal::validate_clients, instance::CoreInstanceConfig,
    peers::credential_manager::validate_managed_credential_set,
};
use uuid::Uuid;

use super::model::{
    AclAction, AclDestination, AclPolicy, AclProtocol, AclProtocolTarget, AclSource,
    CentralNetworkIntent, CredentialGrant, NetworkCredentialIntent, NetworkMemberIntent,
    NetworkMode, member_group_name,
};

#[derive(Clone, Debug, PartialEq)]
pub struct CompiledNetwork {
    pub members: Vec<CompiledMember>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CompiledMember {
    pub member_id: Uuid,
    pub device_id: String,
    pub network_config: NetworkConfig,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum CompileError {
    #[error("display name must not be empty")]
    EmptyDisplayName,
    #[error("network name must not be empty")]
    EmptyNetworkName,
    #[error("network secret must not be empty")]
    EmptyNetworkSecret,
    #[error("invalid network transport settings: {0}")]
    InvalidTransport(String),
    #[error("invalid network URL: {0}")]
    InvalidUrl(String),
    #[error("manual networking requires at least one peer URL")]
    EmptyPeerUrls,
    #[error("duplicate device in network intent: {0}")]
    DuplicateDevice(String),
    #[error("invalid CIDR: {0}")]
    InvalidCidr(String),
    #[error("invalid virtual subnet: {0}")]
    InvalidVirtualSubnet(String),
    #[error("invalid IPv4 address for member {member_id}: {address}")]
    InvalidMemberIp { member_id: Uuid, address: String },
    #[error("duplicate virtual IPv4 address: {0}")]
    DuplicateMemberIp(Ipv4Addr),
    #[error("virtual subnet has no free host address for member {0}")]
    SubnetExhausted(Uuid),
    #[error("invalid credential for member {member_id}: {reason}")]
    InvalidMemberCredential { member_id: Uuid, reason: String },
    #[error("invalid configuration for member {member_id}: {reason}")]
    InvalidMemberConfig { member_id: Uuid, reason: String },
    #[error("duplicate ACL rule id: {0}")]
    DuplicateAclRule(String),
    #[error("invalid ACL rule {rule_id}: {reason}")]
    InvalidAclRule { rule_id: String, reason: String },
    #[error("ACL references unknown member: {0}")]
    UnknownAclMember(Uuid),
    #[error("ACL references an ACL group not present in any credential grant: {0}")]
    UnknownAclGroup(String),
}

/// 在不依赖外部状态的前提下编译完整的中心化网络意图。
///
/// 输入顺序会被规范化，调用方可直接比较编译结果以判断期望状态是否变化。
pub fn compile(intent: &CentralNetworkIntent) -> Result<CompiledNetwork, CompileError> {
    validate_network(intent)?;

    let mut members: Vec<&NetworkMemberIntent> = intent.members.iter().collect();
    members.sort_by(|left, right| {
        left.device_id
            .cmp(&right.device_id)
            .then_with(|| left.id.cmp(&right.id))
    });
    let credentials = normalized_credentials(&intent.credentials)?;
    validate_members(intent, &members, &credentials)?;
    validate_acl(intent.acl_policy.as_ref(), &members, &credentials)?;

    let addresses = assign_addresses(intent.virtual_cidr.as_deref(), &members)?;
    let acl = compile_acl(intent.acl_policy.as_ref(), &members);
    let (networking_method, public_server_url, peer_urls) = compile_mode(&intent.mode)?;
    let managed_credentials: Vec<ManagedCredentialConfig> = credentials
        .iter()
        .map(|credential| compile_managed_credential(credential))
        .collect();

    let compiled_members = members
        .into_iter()
        .map(|member| {
            let credential = member
                .credential_id
                .as_deref()
                .map(|credential_id| credentials_by_id(&credentials)[credential_id]);
            let temporary = credential.is_some();
            let address = addresses.get(&member.id).copied().flatten();
            let network_length = intent
                .virtual_cidr
                .as_deref()
                .map(parse_ipv4_cidr)
                .transpose()?
                .map(|subnet| i32::from(subnet.prefix))
                .or(Some(24));

            let base_config = NetworkConfig {
                prefer_ipv6: Some(intent.prefer_ipv6),
                instance_id: Some(intent.id.to_string()),
                dhcp: Some(address.is_none()),
                virtual_ipv4: address.map(|address| address.to_string()),
                network_length,
                hostname: member.hostname.clone(),
                network_name: Some(intent.network_name.clone()),
                network_secret: (!temporary).then(|| intent.network_secret.clone()),
                networking_method: Some(networking_method as i32),
                public_server_url: public_server_url.clone(),
                peer_urls: peer_urls.clone(),
                secure_mode: if temporary {
                    Some(SecureModeConfig {
                        enabled: true,
                        local_private_key: credential.map(|item| item.secret.clone()),
                        ..Default::default()
                    })
                } else {
                    intent.secure_mode.then(|| SecureModeConfig {
                        enabled: true,
                        ..Default::default()
                    })
                },
                managed_credentials: if intent.secure_mode && !temporary {
                    managed_credentials.clone()
                } else {
                    Vec::new()
                },
                acl: acl.get(&member.id).cloned().flatten(),
                ..Default::default()
            };
            let mut network_config =
                apply_member_override(base_config, member.config_override.as_ref());
            intent.transport.apply_to_config(&mut network_config);
            ensure_p2p_listener(&mut network_config);
            validate_member_config(&network_config).map_err(|error| {
                CompileError::InvalidMemberConfig {
                    member_id: member.id,
                    reason: format!("{error:#}"),
                }
            })?;

            Ok(CompiledMember {
                member_id: member.id,
                device_id: member.device_id.clone(),
                network_config,
            })
        })
        .collect::<Result<Vec<_>, CompileError>>()?;

    Ok(CompiledNetwork {
        members: compiled_members,
    })
}

fn ensure_p2p_listener(config: &mut NetworkConfig) {
    if config.listener_urls.iter().all(String::is_empty) && config.disable_p2p != Some(true) {
        // 为每个实例分配操作系统随机端口；启用 IPv6 时内核会补充 IPv6 伴随监听并通告实际绑定端口。
        config.listener_urls = vec!["udp://0.0.0.0:0".to_owned()];
    }
}

fn validate_member_config(config: &NetworkConfig) -> anyhow::Result<()> {
    let normalized = CoreInstanceConfig::from_toml(&config.gen_config()?)?;
    if let Some(portal) = &normalized.vpn_portal {
        validate_clients(
            portal,
            &CoreInstanceRuntimeConfig {
                services: normalized.connectivity.runtime,
                peer: normalized.peer.snapshot.into(),
            },
        )?;
    }
    Ok(())
}

fn apply_member_override(
    base: NetworkConfig,
    config_override: Option<&NetworkConfig>,
) -> NetworkConfig {
    let Some(config_override) = config_override else {
        return base;
    };
    let mut merged = config_override.clone();
    merged.prefer_ipv6 = merged.prefer_ipv6.or(base.prefer_ipv6);
    merged.instance_id = base.instance_id;
    merged.dhcp = base.dhcp;
    merged.dhcp_ipv4_cidr = base.dhcp_ipv4_cidr;
    merged.dhcpv6 = base.dhcpv6;
    merged.dhcp_ipv6_cidr = base.dhcp_ipv6_cidr;
    merged.virtual_ipv4 = base.virtual_ipv4;
    merged.network_length = base.network_length;
    merged.hostname = base.hostname;
    merged.network_name = base.network_name;
    merged.network_secret = base.network_secret;
    merged.networking_method = base.networking_method;
    merged.public_server_url = base.public_server_url;
    merged.peer_urls = base.peer_urls;
    merged.peers = base.peers;
    merged.secure_mode = base.secure_mode;
    merged.managed_credentials = base.managed_credentials;
    merged.acl = base.acl;
    merged.credential_file = None;
    merged
}

fn validate_network(intent: &CentralNetworkIntent) -> Result<(), CompileError> {
    intent
        .transport
        .validate()
        .map_err(CompileError::InvalidTransport)?;
    if intent.display_name.trim().is_empty() {
        return Err(CompileError::EmptyDisplayName);
    }
    if intent.network_name.trim().is_empty() {
        return Err(CompileError::EmptyNetworkName);
    }
    if intent.network_secret.is_empty() {
        return Err(CompileError::EmptyNetworkSecret);
    }
    compile_mode(&intent.mode)?;
    Ok(())
}

fn compile_mode(
    mode: &NetworkMode,
) -> Result<(NetworkingMethod, Option<String>, Vec<String>), CompileError> {
    match mode {
        NetworkMode::PublicServer { url } => {
            validate_url(url)?;
            Ok((
                NetworkingMethod::PublicServer,
                Some(url.clone()),
                Vec::new(),
            ))
        }
        NetworkMode::Manual { peer_urls } => {
            if peer_urls.is_empty() {
                return Err(CompileError::EmptyPeerUrls);
            }
            for peer_url in peer_urls {
                validate_url(peer_url)?;
            }
            let mut peer_urls = peer_urls.clone();
            peer_urls.sort();
            peer_urls.dedup();
            Ok((NetworkingMethod::Manual, None, peer_urls))
        }
        NetworkMode::Standalone => Ok((NetworkingMethod::Standalone, None, Vec::new())),
        NetworkMode::Gateway {
            peer_urls,
            listeners,
        } => {
            if peer_urls.is_empty() {
                return Err(CompileError::EmptyPeerUrls);
            }
            validate_gateway_listeners(listeners)?;
            let mut normalized = Vec::with_capacity(peer_urls.len());
            for peer_url in peer_urls {
                validate_url(peer_url)?;
                if !normalized.contains(peer_url) {
                    normalized.push(peer_url.clone());
                }
            }
            Ok((NetworkingMethod::Manual, None, normalized))
        }
    }
}

pub(crate) fn parse_gateway_listener_url(value: &str) -> Result<url::Url, String> {
    let trimmed = value.trim();
    let url = url::Url::parse(trimmed).map_err(|_| format!("invalid listener URL: {trimmed}"))?;
    if !matches!(
        url.scheme(),
        "udp" | "tcp" | "quic" | "ws" | "wss" | "wg" | "faketcp"
    ) {
        return Err(format!(
            "unsupported gateway listener protocol '{}': {trimmed}",
            url.scheme()
        ));
    }
    if !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || (!url.path().is_empty() && url.path() != "/")
    {
        return Err(format!(
            "gateway listener URL must contain only scheme, literal IP and port: {trimmed}"
        ));
    }
    let host = url
        .host_str()
        .ok_or_else(|| format!("gateway listener URL missing bind IP: {trimmed}"))?
        .trim_matches(|c| c == '[' || c == ']');
    host.parse::<std::net::IpAddr>()
        .map_err(|_| format!("gateway listener host must be a literal IP address: {trimmed}"))?;
    let port = url
        .port()
        .ok_or_else(|| format!("gateway listener URL must specify an explicit port: {trimmed}"))?;
    if port == 0 {
        return Err(format!("gateway listener port must be non-zero: {trimmed}"));
    }
    Ok(url)
}

fn validate_gateway_listeners(listeners: &[String]) -> Result<(), CompileError> {
    for listener in listeners {
        parse_gateway_listener_url(listener)
            .map_err(|_| CompileError::InvalidUrl(listener.to_owned()))?;
    }
    Ok(())
}

fn validate_url(value: &str) -> Result<(), CompileError> {
    let url = url::Url::parse(value).map_err(|_| CompileError::InvalidUrl(value.to_owned()))?;
    validate_manual_url(&url).map_err(|_| CompileError::InvalidUrl(value.to_owned()))
}

fn normalized_credentials(
    credentials: &[NetworkCredentialIntent],
) -> Result<Vec<&NetworkCredentialIntent>, CompileError> {
    let mut credentials: Vec<_> = credentials.iter().collect();
    credentials.sort_by(|left, right| left.id.cmp(&right.id));
    let mut secrets = HashSet::new();
    for credential in &credentials {
        if credential.id.trim().is_empty()
            || credential.id.trim() != credential.id
            || credential.secret.is_empty()
            || credential.secret.trim() != credential.secret
        {
            return Err(CompileError::InvalidMemberCredential {
                member_id: Uuid::nil(),
                reason: "credential id and secret must be non-empty canonical values".to_owned(),
            });
        }
        if !secrets.insert(credential.secret.as_str()) {
            return Err(CompileError::InvalidMemberCredential {
                member_id: Uuid::nil(),
                reason: format!(
                    "credential {} reuses another credential's key material",
                    credential.id
                ),
            });
        }
        for cidr in &credential.grant.allowed_proxy_cidrs {
            validate_cidr(cidr)?;
        }
        if credential
            .grant
            .acl_groups
            .iter()
            .any(|group| group.trim().is_empty())
        {
            return Err(CompileError::InvalidMemberCredential {
                member_id: Uuid::nil(),
                reason: format!("credential {} contains an empty ACL group", credential.id),
            });
        }
    }
    let runtime_credentials: Vec<_> = credentials
        .iter()
        .map(|credential| compile_managed_credential(credential))
        .collect();
    validate_managed_credential_set(&runtime_credentials).map_err(|reason| {
        CompileError::InvalidMemberCredential {
            member_id: Uuid::nil(),
            reason,
        }
    })?;
    Ok(credentials)
}

fn credentials_by_id<'a>(
    credentials: &'a [&NetworkCredentialIntent],
) -> HashMap<&'a str, &'a NetworkCredentialIntent> {
    credentials
        .iter()
        .map(|credential| (credential.id.as_str(), *credential))
        .collect()
}

fn validate_members(
    intent: &CentralNetworkIntent,
    members: &[&NetworkMemberIntent],
    credentials: &[&NetworkCredentialIntent],
) -> Result<(), CompileError> {
    let mut device_ids = HashSet::new();
    let credential_by_id = credentials_by_id(credentials);

    for member in members {
        if member.device_id.trim().is_empty() || !device_ids.insert(member.device_id.as_str()) {
            return Err(CompileError::DuplicateDevice(member.device_id.clone()));
        }
        let Some(credential_id) = member.credential_id.as_deref() else {
            if intent.acl_policy.is_some()
                && member.acl_group_secret.as_deref().is_none_or(str::is_empty)
            {
                return Err(CompileError::InvalidMemberCredential {
                    member_id: member.id,
                    reason: "a permanent ACL member requires an ACL group secret".to_owned(),
                });
            }
            continue;
        };
        if member.acl_group_secret.is_some() {
            return Err(CompileError::InvalidMemberCredential {
                member_id: member.id,
                reason: "a temporary member must not receive an ACL group secret".to_owned(),
            });
        }
        if !intent.secure_mode {
            return Err(CompileError::InvalidMemberCredential {
                member_id: member.id,
                reason: "temporary members require secure mode".to_owned(),
            });
        }
        let credential = credential_by_id.get(credential_id).copied().ok_or(
            CompileError::InvalidMemberCredential {
                member_id: member.id,
                reason: format!("credential {credential_id} does not exist"),
            },
        )?;
        if credential.grant.reusable {
            return Err(CompileError::InvalidMemberCredential {
                member_id: member.id,
                reason: "a member credential must be non-reusable".to_owned(),
            });
        }
        let required_group = member_group_name(member.id);
        if !credential.grant.acl_groups.contains(&required_group) {
            return Err(CompileError::InvalidMemberCredential {
                member_id: member.id,
                reason: format!("grant must contain dedicated ACL group {required_group}"),
            });
        }
    }
    Ok(())
}

#[derive(Clone, Copy)]
struct Ipv4Subnet {
    network: u32,
    broadcast: u32,
    prefix: u8,
}

fn parse_ipv4_cidr(value: &str) -> Result<Ipv4Subnet, CompileError> {
    let (address, prefix) = value
        .split_once('/')
        .ok_or_else(|| CompileError::InvalidVirtualSubnet(value.to_owned()))?;
    let address: Ipv4Addr = address
        .parse()
        .map_err(|_| CompileError::InvalidVirtualSubnet(value.to_owned()))?;
    let prefix: u8 = prefix
        .parse()
        .ok()
        .filter(|prefix| *prefix <= 32)
        .ok_or_else(|| CompileError::InvalidVirtualSubnet(value.to_owned()))?;
    let mask = if prefix == 0 {
        0
    } else {
        u32::MAX << (32 - prefix)
    };
    let network = u32::from(address) & mask;
    Ok(Ipv4Subnet {
        network,
        broadcast: network | !mask,
        prefix,
    })
}

fn assign_addresses(
    virtual_cidr: Option<&str>,
    members: &[&NetworkMemberIntent],
) -> Result<HashMap<Uuid, Option<Ipv4Addr>>, CompileError> {
    let subnet = virtual_cidr.map(parse_ipv4_cidr).transpose()?;
    let mut used = HashSet::new();
    let mut result = HashMap::new();

    for member in members {
        let Some(value) = member.virtual_ipv4.as_deref() else {
            continue;
        };
        let address: Ipv4Addr = value.parse().map_err(|_| CompileError::InvalidMemberIp {
            member_id: member.id,
            address: value.to_owned(),
        })?;
        if let Some(subnet) = subnet {
            let raw = u32::from(address);
            if raw <= subnet.network || raw >= subnet.broadcast {
                return Err(CompileError::InvalidMemberIp {
                    member_id: member.id,
                    address: value.to_owned(),
                });
            }
        }
        if !used.insert(address) {
            return Err(CompileError::DuplicateMemberIp(address));
        }
        result.insert(member.id, Some(address));
    }

    // 手动指定地址优先于历史自动分配；在分配新地址前先保留所有仍有效的既有分配。
    if let Some(subnet) = subnet {
        for member in members {
            if result.contains_key(&member.id) {
                continue;
            }
            let Some(address) = member
                .allocated_ipv4
                .as_deref()
                .and_then(|value| value.parse::<Ipv4Addr>().ok())
            else {
                continue;
            };
            let raw = u32::from(address);
            if raw > subnet.network && raw < subnet.broadcast && used.insert(address) {
                result.insert(member.id, Some(address));
            }
        }
    }

    for member in members {
        if result.contains_key(&member.id) {
            continue;
        }
        let Some(subnet) = subnet else {
            result.insert(member.id, None);
            continue;
        };
        let address = (subnet.network.saturating_add(1)..subnet.broadcast)
            .map(Ipv4Addr::from)
            .find(|candidate| !used.contains(candidate))
            .ok_or(CompileError::SubnetExhausted(member.id))?;
        used.insert(address);
        result.insert(member.id, Some(address));
    }
    Ok(result)
}

fn validate_cidr(value: &str) -> Result<(), CompileError> {
    value
        .parse::<cidr::IpCidr>()
        .map(|_| ())
        .map_err(|_| CompileError::InvalidCidr(value.to_owned()))
}

fn normalized_grant(grant: &CredentialGrant) -> CredentialGrant {
    let mut grant = grant.clone();
    grant.acl_groups.sort();
    grant.acl_groups.dedup();
    grant.allowed_proxy_cidrs.sort();
    grant.allowed_proxy_cidrs.dedup();
    grant
}

fn compile_managed_credential(credential: &NetworkCredentialIntent) -> ManagedCredentialConfig {
    let grant = normalized_grant(&credential.grant);
    ManagedCredentialConfig {
        credential_id: credential.id.clone(),
        credential_secret: credential.secret.clone(),
        groups: grant.acl_groups,
        allow_relay: grant.allow_relay,
        allowed_proxy_cidrs: grant.allowed_proxy_cidrs,
        expiry_unix: credential.expiry_unix,
        reusable: Some(grant.reusable),
    }
}

fn validate_acl(
    policy: Option<&AclPolicy>,
    members: &[&NetworkMemberIntent],
    credentials: &[&NetworkCredentialIntent],
) -> Result<(), CompileError> {
    let Some(policy) = policy else {
        return Ok(());
    };
    let member_ids: HashSet<_> = members.iter().map(|member| member.id).collect();
    let granted_groups: HashSet<&str> = credentials
        .iter()
        .flat_map(|credential| credential.grant.acl_groups.iter().map(String::as_str))
        .collect();
    for member_id in policy.member_defaults.keys() {
        if !member_ids.contains(member_id) {
            return Err(CompileError::UnknownAclMember(*member_id));
        }
    }
    let mut rule_ids = HashSet::new();

    for rule in &policy.rules {
        if rule.id.trim().is_empty() || !rule_ids.insert(rule.id.as_str()) {
            return Err(CompileError::DuplicateAclRule(rule.id.clone()));
        }
        if rule.name.trim().is_empty()
            || rule.sources.is_empty()
            || rule.destinations.is_empty()
            || rule.protocols.is_empty()
        {
            return Err(CompileError::InvalidAclRule {
                rule_id: rule.id.clone(),
                reason: "name, sources, destinations and protocols must not be empty".to_owned(),
            });
        }
        for source in &rule.sources {
            match source {
                AclSource::All => {}
                AclSource::Member { member_id } if member_ids.contains(member_id) => {}
                AclSource::Member { member_id } => {
                    return Err(CompileError::UnknownAclMember(*member_id));
                }
                AclSource::Group { name } if granted_groups.contains(name.as_str()) => {}
                AclSource::Group { name } => {
                    return Err(CompileError::UnknownAclGroup(name.clone()));
                }
            }
        }
        for destination in &rule.destinations {
            let member_id = match destination {
                AclDestination::All => continue,
                AclDestination::Address { cidrs } => {
                    if cidrs.is_empty() {
                        return Err(CompileError::InvalidAclRule {
                            rule_id: rule.id.clone(),
                            reason: "address destination must not be empty".to_owned(),
                        });
                    }
                    for cidr in cidrs {
                        validate_cidr(cidr)?;
                    }
                    continue;
                }
                AclDestination::Member { member_id } | AclDestination::Subnet { member_id, .. } => {
                    member_id
                }
            };
            if !member_ids.contains(member_id) {
                return Err(CompileError::UnknownAclMember(*member_id));
            }
            if let AclDestination::Subnet { cidrs, .. } = destination {
                if cidrs.is_empty() {
                    return Err(CompileError::InvalidAclRule {
                        rule_id: rule.id.clone(),
                        reason: "subnet destination must contain at least one CIDR".to_owned(),
                    });
                }
                for cidr in cidrs {
                    validate_cidr(cidr)?;
                }
            }
        }
        for target in &rule.protocols {
            validate_protocol_target(&rule.id, target)?;
        }
    }
    Ok(())
}

fn validate_protocol_target(rule_id: &str, target: &AclProtocolTarget) -> Result<(), CompileError> {
    if target.stateful && target.protocol != AclProtocol::Tcp {
        return Err(CompileError::InvalidAclRule {
            rule_id: rule_id.to_owned(),
            reason: "stateful is only supported for TCP".to_owned(),
        });
    }
    if !matches!(target.protocol, AclProtocol::Tcp | AclProtocol::Udp) && !target.ports.is_empty() {
        return Err(CompileError::InvalidAclRule {
            rule_id: rule_id.to_owned(),
            reason: "only TCP and UDP protocols accept ports".to_owned(),
        });
    }
    for port in &target.ports {
        let valid = match port.split_once('-') {
            Some((start, end)) => matches!(
                (start.parse::<u16>(), end.parse::<u16>()),
                (Ok(start), Ok(end)) if start > 0 && start <= end
            ),
            None => port.parse::<u16>().is_ok_and(|port| port > 0),
        };
        if !valid {
            return Err(CompileError::InvalidAclRule {
                rule_id: rule_id.to_owned(),
                reason: format!("invalid port {port}"),
            });
        }
    }
    Ok(())
}

fn compile_acl(
    policy: Option<&AclPolicy>,
    members: &[&NetworkMemberIntent],
) -> HashMap<Uuid, Option<Acl>> {
    let Some(policy) = policy else {
        return members.iter().map(|member| (member.id, None)).collect();
    };
    // 永久成员已持有网络管理员密钥并彼此信任，共享分组证明仅用于表达策略而非隔离管理员；
    // 非受信任设备必须使用临时凭据身份。
    let permanent_groups: Vec<_> = members
        .iter()
        .filter(|member| member.credential_id.is_none())
        .map(|member| easytier::proto::acl::GroupIdentity {
            group_name: member_group_name(member.id),
            group_secret: member
                .acl_group_secret
                .clone()
                .expect("validated permanent ACL group secret"),
        })
        .collect();
    let mut inbound: HashMap<Uuid, Vec<Rule>> = members
        .iter()
        .map(|member| (member.id, Vec::new()))
        .collect();
    let mut forward: HashMap<Uuid, Vec<Rule>> = members
        .iter()
        .map(|member| (member.id, Vec::new()))
        .collect();

    let enabled: Vec<_> = policy.rules.iter().filter(|rule| rule.enabled).collect();
    for (position, policy_rule) in enabled.iter().enumerate() {
        let mut source_groups = if policy_rule
            .sources
            .iter()
            .any(|source| matches!(source, AclSource::All))
        {
            Vec::new()
        } else {
            let mut groups = Vec::new();
            for source in &policy_rule.sources {
                match source {
                    AclSource::All => unreachable!("handled above"),
                    AclSource::Member { member_id } => {
                        groups.push(member_group_name(*member_id));
                    }
                    AclSource::Group { name } => groups.push(name.clone()),
                }
            }
            groups
        };
        source_groups.sort();
        source_groups.dedup();
        let priority = ((enabled.len() - position) * 100 + policy.member_defaults.len()) as u32;

        for destination in &policy_rule.destinations {
            let targets: Vec<(Uuid, bool, Vec<String>)> = match destination {
                AclDestination::All => members
                    .iter()
                    .flat_map(|member| {
                        [
                            (member.id, false, Vec::new()),
                            (member.id, true, Vec::new()),
                        ]
                    })
                    .collect(),
                AclDestination::Address { cidrs } => {
                    let mut cidrs = cidrs.clone();
                    cidrs.sort();
                    cidrs.dedup();
                    members
                        .iter()
                        .flat_map(|member| {
                            [
                                (member.id, false, cidrs.clone()),
                                (member.id, true, cidrs.clone()),
                            ]
                        })
                        .collect()
                }
                AclDestination::Member { member_id } => {
                    vec![(*member_id, false, Vec::new())]
                }
                AclDestination::Subnet { member_id, cidrs } => {
                    let mut cidrs = cidrs.clone();
                    cidrs.sort();
                    cidrs.dedup();
                    vec![(*member_id, true, cidrs)]
                }
            };
            for (member_id, is_forward, destination_ips) in targets {
                let accumulator = if is_forward {
                    forward.get_mut(&member_id).expect("validated ACL member")
                } else {
                    inbound.get_mut(&member_id).expect("validated ACL member")
                };
                for protocol in &policy_rule.protocols {
                    accumulator.push(Rule {
                        name: format!("{}:{}", policy_rule.id, protocol_name(protocol.protocol)),
                        description: policy_rule.name.clone(),
                        priority,
                        enabled: true,
                        protocol: core_protocol(protocol.protocol) as i32,
                        ports: protocol.ports.clone(),
                        source_ips: Vec::new(),
                        destination_ips: destination_ips.clone(),
                        source_ports: Vec::new(),
                        action: core_action(policy_rule.action) as i32,
                        rate_limit: 0,
                        burst_limit: 0,
                        stateful: protocol.stateful,
                        source_groups: source_groups.clone(),
                        destination_groups: Vec::new(),
                    });
                }
            }
        }
    }

    for (position, (source_id, action)) in policy.member_defaults.iter().enumerate() {
        let rule = Rule {
            name: format!("member-default:{source_id}"),
            priority: (position + 1) as u32,
            enabled: true,
            protocol: Protocol::Any as i32,
            action: core_action(*action) as i32,
            source_groups: vec![member_group_name(*source_id)],
            ..Default::default()
        };
        for rules in inbound.values_mut().chain(forward.values_mut()) {
            rules.push(rule.clone());
        }
    }

    members
        .iter()
        .map(|member| {
            let chains = vec![
                Chain {
                    name: "inbound".to_owned(),
                    chain_type: ChainType::Inbound as i32,
                    description: "compiled from central network intent".to_owned(),
                    enabled: true,
                    rules: inbound.remove(&member.id).unwrap_or_default(),
                    default_action: core_action(policy.default_action) as i32,
                },
                Chain {
                    name: "forward".to_owned(),
                    chain_type: ChainType::Forward as i32,
                    description: "compiled from central network intent".to_owned(),
                    enabled: true,
                    rules: forward.remove(&member.id).unwrap_or_default(),
                    default_action: core_action(policy.default_action) as i32,
                },
            ];
            let own_groups = if member.credential_id.is_none() {
                vec![member_group_name(member.id)]
            } else {
                Vec::new()
            };
            // 按需裁剪分组声明：仅下发本节点自身身份以及本节点规则/Portal 实际引用到的永久成员分组，
            // 避免增删无关成员时触发全网所有节点配置哈希变更与无谓刷新。
            let declares = if member.credential_id.is_none() {
                let mut needed_groups: HashSet<&str> =
                    own_groups.iter().map(String::as_str).collect();
                for chain in &chains {
                    for rule in &chain.rules {
                        needed_groups.extend(rule.source_groups.iter().map(String::as_str));
                        needed_groups.extend(rule.destination_groups.iter().map(String::as_str));
                    }
                }
                if let Some(portal) = member
                    .config_override
                    .as_ref()
                    .and_then(|config| config.vpn_portal_config.as_ref())
                {
                    for client in &portal.clients {
                        needed_groups.extend(client.groups.iter().map(String::as_str));
                    }
                }
                permanent_groups
                    .iter()
                    .filter(|identity| needed_groups.contains(identity.group_name.as_str()))
                    .cloned()
                    .collect()
            } else {
                Vec::new()
            };
            (
                member.id,
                Some(Acl {
                    acl_v1: Some(AclV1 {
                        chains,
                        group: Some(GroupInfo {
                            declares,
                            members: own_groups,
                        }),
                    }),
                }),
            )
        })
        .collect()
}

fn core_action(action: AclAction) -> Action {
    match action {
        AclAction::Allow => Action::Allow,
        AclAction::Deny => Action::Drop,
    }
}

fn core_protocol(protocol: AclProtocol) -> Protocol {
    match protocol {
        AclProtocol::Tcp => Protocol::Tcp,
        AclProtocol::Udp => Protocol::Udp,
        AclProtocol::Icmp => Protocol::Icmp,
        AclProtocol::Icmpv6 => Protocol::IcmPv6,
        AclProtocol::Any => Protocol::Any,
    }
}

fn protocol_name(protocol: AclProtocol) -> &'static str {
    match protocol {
        AclProtocol::Tcp => "tcp",
        AclProtocol::Udp => "udp",
        AclProtocol::Icmp => "icmp",
        AclProtocol::Icmpv6 => "icmpv6",
        AclProtocol::Any => "any",
    }
}

#[cfg(test)]
mod tests {
    use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64_STANDARD};
    use easytier::proto::{acl::ChainType, api::manage::NetworkingMethod};
    use uuid::Uuid;

    use super::*;
    use crate::central_network::model::{
        AclAction, AclDestination, AclPolicy, AclProtocol, AclProtocolTarget, AclRule, AclSource,
        CentralNetworkIntent, CredentialGrant, NetworkCredentialIntent, NetworkMemberIntent,
        NetworkMode, member_group_name,
    };

    fn member(id: u128, device_id: &str, credential_id: Option<&str>) -> NetworkMemberIntent {
        NetworkMemberIntent {
            id: Uuid::from_u128(id),
            device_id: device_id.to_owned(),
            hostname: Some(device_id.to_owned()),
            virtual_ipv4: None,
            allocated_ipv4: None,
            config_override: None,
            credential_id: credential_id.map(str::to_owned),
            acl_group_secret: credential_id
                .is_none()
                .then(|| format!("group-secret-{device_id}")),
        }
    }

    fn credential(id: &str, member_id: Option<Uuid>) -> NetworkCredentialIntent {
        NetworkCredentialIntent {
            id: id.to_owned(),
            secret: credential_secret(id),
            expiry_unix: 2_000_000_000,
            grant: CredentialGrant {
                acl_groups: member_id.into_iter().map(member_group_name).collect(),
                allow_relay: true,
                allowed_proxy_cidrs: vec!["10.90.0.0/24".to_owned()],
                reusable: member_id.is_none(),
            },
        }
    }

    fn credential_secret(id: &str) -> String {
        let mut secret = [0u8; 32];
        for (index, byte) in id.bytes().enumerate() {
            secret[index % secret.len()] ^= byte;
        }
        BASE64_STANDARD.encode(secret)
    }

    fn intent() -> CentralNetworkIntent {
        let temporary = member(2, "device-b", Some("temporary"));
        CentralNetworkIntent {
            id: Uuid::from_u128(100),
            user_id: 7,
            display_name: "Engineering".to_owned(),
            network_name: "engineering".to_owned(),
            network_secret: "network-secret".to_owned(),
            mode: NetworkMode::Manual {
                peer_urls: vec!["tcp://gateway.example.com:11010".to_owned()],
            },
            virtual_cidr: Some("10.42.0.0/29".to_owned()),
            secure_mode: true,
            prefer_ipv6: false,
            transport: Default::default(),
            members: vec![temporary.clone(), member(1, "device-a", None)],
            credentials: vec![
                credential("temporary", Some(temporary.id)),
                credential("invite", None),
            ],
            acl_policy: Some(AclPolicy {
                default_action: AclAction::Deny,
                member_defaults: Default::default(),
                rules: vec![AclRule {
                    id: "allow-temporary".to_owned(),
                    name: "allow temporary member".to_owned(),
                    enabled: true,
                    action: AclAction::Allow,
                    sources: vec![AclSource::Member {
                        member_id: temporary.id,
                    }],
                    destinations: vec![AclDestination::Member {
                        member_id: Uuid::from_u128(1),
                    }],
                    protocols: vec![AclProtocolTarget {
                        protocol: AclProtocol::Tcp,
                        ports: vec!["443".to_owned()],
                        stateful: true,
                    }],
                }],
            }),
        }
    }

    #[test]
    fn network_transport_overrides_permanent_and_temporary_members_without_losing_node_fields() {
        let mut intent = intent();
        for member in &mut intent.members {
            member.config_override = Some(NetworkConfig {
                data_compress_algo: Some(1),
                enable_kcp_proxy: Some(true),
                disable_kcp_input: Some(true),
                enable_quic_proxy: Some(true),
                disable_quic_input: Some(true),
                encryption_algorithm: Some("xor".to_owned()),
                disable_encryption: Some(true),
                default_protocol: Some("tcp".to_owned()),
                tld_dns_zone: Some("old.mesh.".to_owned()),
                mtu: Some(1300),
                ..Default::default()
            });
        }
        intent.transport = super::super::model::NetworkTransportSettings {
            enable_udp_fec: None,
            enable_udp_fec_kcp: None,
            enable_udp_fec_quic: None,
            enable_mss_clamp: None,
            data_compress_algo: Some(2),
            enable_kcp_proxy: Some(false),
            disable_kcp_input: Some(false),
            enable_quic_proxy: Some(false),
            disable_quic_input: Some(false),
            encryption_algorithm: Some("aes-256-gcm".to_owned()),
            disable_encryption: Some(false),
            default_protocol: Some("udp".to_owned()),
            tld_dns_zone: Some("new.mesh.".to_owned()),
        };
        let compiled = compile(&intent).unwrap();
        assert_eq!(compiled.members.len(), 2);
        for member in compiled.members {
            let config = member.network_config;
            assert_eq!(config.data_compress_algo, Some(2));
            assert_eq!(config.enable_kcp_proxy, Some(false));
            assert_eq!(config.disable_kcp_input, Some(false));
            assert_eq!(config.enable_quic_proxy, Some(false));
            assert_eq!(config.disable_quic_input, Some(false));
            assert_eq!(config.encryption_algorithm.as_deref(), Some("aes-256-gcm"));
            assert_eq!(config.disable_encryption, Some(false));
            assert_eq!(config.default_protocol.as_deref(), Some("udp"));
            assert_eq!(config.tld_dns_zone.as_deref(), Some("new.mesh."));
            assert_eq!(config.mtu, Some(1300));
        }
    }

    #[test]
    fn omitted_network_transport_inherits_existing_member_values() {
        let mut intent = intent();
        intent.members[0].config_override = Some(NetworkConfig {
            data_compress_algo: Some(2),
            enable_kcp_proxy: Some(true),
            disable_kcp_input: Some(true),
            enable_quic_proxy: Some(false),
            disable_quic_input: Some(false),
            encryption_algorithm: Some("chacha20".to_owned()),
            disable_encryption: Some(false),
            default_protocol: Some("udp".to_owned()),
            tld_dns_zone: Some("inherited.mesh.".to_owned()),
            ..Default::default()
        });
        let inherited = compile(&intent).unwrap();
        let config = &inherited
            .members
            .iter()
            .find(|member| member.device_id == intent.members[0].device_id)
            .unwrap()
            .network_config;
        assert_eq!(config.data_compress_algo, Some(2));
        assert_eq!(config.enable_kcp_proxy, Some(true));
        assert_eq!(config.disable_kcp_input, Some(true));
        assert_eq!(config.encryption_algorithm.as_deref(), Some("chacha20"));
        assert_eq!(config.disable_encryption, Some(false));
        assert_eq!(config.default_protocol.as_deref(), Some("udp"));
        assert_eq!(config.tld_dns_zone.as_deref(), Some("inherited.mesh."));
        intent.transport.enable_kcp_proxy = Some(false);
        let partial = compile(&intent).unwrap();
        let config = &partial
            .members
            .iter()
            .find(|member| member.device_id == intent.members[0].device_id)
            .unwrap()
            .network_config;
        assert_eq!(config.enable_kcp_proxy, Some(false));
        assert_eq!(config.disable_kcp_input, Some(true));
        assert_eq!(config.data_compress_algo, Some(2));
    }

    #[test]
    fn invalid_network_compression_is_rejected_even_without_members() {
        let mut intent = intent();
        intent.members.clear();
        intent.credentials.clear();
        intent.transport.data_compress_algo = Some(0);
        assert!(matches!(
            compile(&intent),
            Err(CompileError::InvalidTransport(_))
        ));
    }

    #[test]
    fn compilation_is_deterministic_and_preserves_complete_grants() {
        let original = intent();
        let mut reordered = original.clone();
        reordered.members.reverse();
        reordered.credentials.reverse();

        let first = compile(&original).unwrap();
        let second = compile(&reordered).unwrap();
        assert_eq!(first, second);
        assert_eq!(first.members[0].device_id, "device-a");
        assert_eq!(
            first.members[0].network_config.virtual_ipv4.as_deref(),
            Some("10.42.0.1")
        );

        let managed = &first.members[0].network_config.managed_credentials;
        assert_eq!(managed.len(), 2);
        let temporary = managed
            .iter()
            .find(|item| item.credential_id == "temporary")
            .unwrap();
        assert_eq!(
            temporary.groups,
            vec![member_group_name(Uuid::from_u128(2))]
        );
        assert!(temporary.allow_relay);
        assert_eq!(temporary.allowed_proxy_cidrs, vec!["10.90.0.0/24"]);
        assert_eq!(temporary.reusable, Some(false));
    }

    #[test]
    fn peer_schemes_are_validated_even_without_members() {
        for members in [Vec::new(), intent().members] {
            for url in [
                "tcp://gateway.example.com:11010",
                "http://discovery.example.com/peers",
                "https://discovery.example.com/peers",
                "txt://discovery.example.com",
                "srv://discovery.example.com",
                "bogus://gateway.example.com:11010",
            ] {
                let mut candidate = intent();
                candidate.members = members.clone();
                candidate.acl_policy = None;
                for mode in [
                    NetworkMode::Manual {
                        peer_urls: vec![url.to_owned()],
                    },
                    NetworkMode::PublicServer {
                        url: url.to_owned(),
                    },
                ] {
                    candidate.mode = mode;
                    let result = compile(&candidate);
                    if url.starts_with("bogus:") {
                        assert_eq!(result, Err(CompileError::InvalidUrl(url.to_owned())));
                    } else {
                        result.unwrap();
                    }
                }
            }
        }
    }

    #[test]
    fn member_proxy_networks_must_convert_to_core_config() {
        let mut candidate = intent();
        candidate.members[1].config_override = Some(NetworkConfig {
            proxy_cidrs: vec!["198.18.240.0/24".to_owned()],
            ..Default::default()
        });
        compile(&candidate).unwrap();
        candidate.members[1]
            .config_override
            .as_mut()
            .unwrap()
            .proxy_cidrs
            .push("2001:db8:240::/64".to_owned());
        assert!(matches!(
            compile(&candidate),
            Err(CompileError::InvalidMemberConfig { member_id, reason })
                if member_id == candidate.members[1].id && reason.contains("2001:db8:240::/64")
        ));
    }

    #[test]
    fn member_portal_clients_use_core_validation() {
        use easytier::proto::api::manage::{VpnPortalClientConfig, VpnPortalConfig};

        let mut candidate = intent();
        let client = VpnPortalClientConfig {
            name: "client-one".to_owned(),
            virtual_ip: "10.42.0.5/29".to_owned(),
            groups: vec![member_group_name(Uuid::from_u128(1))],
        };
        let mut portal = VpnPortalConfig {
            enabled: Some(true),
            wireguard_listen: "0.0.0.0:22020".to_owned(),
            wireguard_private_key: Some(credential_secret("portal")),
            clients: vec![client.clone()],
        };
        let mut overrides = NetworkConfig {
            vpn_portal_config: Some(portal.clone()),
            ..Default::default()
        };
        candidate.members[1].config_override = Some(overrides.clone());
        compile(&candidate).unwrap();

        for clients in [
            vec![
                client.clone(),
                VpnPortalClientConfig {
                    name: "client-two".to_owned(),
                    ..client.clone()
                },
            ],
            vec![
                client.clone(),
                VpnPortalClientConfig {
                    virtual_ip: "10.42.0.6/29".to_owned(),
                    ..client.clone()
                },
            ],
            vec![VpnPortalClientConfig {
                virtual_ip: "invalid-ip".to_owned(),
                ..client.clone()
            }],
            vec![VpnPortalClientConfig {
                virtual_ip: "10.42.0.0/29".to_owned(),
                ..client.clone()
            }],
            vec![VpnPortalClientConfig {
                virtual_ip: "10.42.0.7/29".to_owned(),
                ..client.clone()
            }],
            vec![VpnPortalClientConfig {
                virtual_ip: "10.42.0.1/29".to_owned(),
                ..client.clone()
            }],
            vec![VpnPortalClientConfig {
                groups: vec!["not-declared".to_owned()],
                ..client
            }],
        ] {
            portal.clients = clients;
            overrides.vpn_portal_config = Some(portal.clone());
            candidate.members[1].config_override = Some(overrides.clone());
            assert!(matches!(
                compile(&candidate),
                Err(CompileError::InvalidMemberConfig { .. })
            ));
        }
        portal.clients.clear();
        overrides.vpn_portal_config = Some(portal);
        candidate.members[1].config_override = Some(overrides);
        compile(&candidate).unwrap();
    }

    #[test]
    fn temporary_member_only_receives_its_credential_material() {
        let compiled = compile(&intent()).unwrap();
        let temporary = compiled
            .members
            .iter()
            .find(|member| member.device_id == "device-b")
            .unwrap();

        assert_eq!(temporary.network_config.network_secret, None);
        assert!(temporary.network_config.managed_credentials.is_empty());
        assert_eq!(
            temporary
                .network_config
                .secure_mode
                .as_ref()
                .unwrap()
                .local_private_key
                .as_deref(),
            Some(credential_secret("temporary").as_str())
        );

        let group = temporary
            .network_config
            .acl
            .as_ref()
            .unwrap()
            .acl_v1
            .as_ref()
            .unwrap()
            .group
            .as_ref()
            .unwrap();
        assert!(group.members.is_empty());
        assert!(group.declares.is_empty());
    }

    #[test]
    fn acl_member_references_compile_to_authenticated_groups() {
        let compiled = compile(&intent()).unwrap();
        let destination = &compiled.members[0].network_config;
        assert_eq!(
            destination.networking_method,
            Some(NetworkingMethod::Manual as i32)
        );
        let acl = destination.acl.as_ref().unwrap().acl_v1.as_ref().unwrap();
        let inbound = acl
            .chains
            .iter()
            .find(|chain| chain.chain_type == ChainType::Inbound as i32)
            .unwrap();
        assert_eq!(
            inbound.rules[0].source_groups,
            vec![member_group_name(Uuid::from_u128(2))]
        );
        assert!(
            acl.group
                .as_ref()
                .unwrap()
                .declares
                .iter()
                .all(|identity| identity.group_name != member_group_name(Uuid::from_u128(2)))
        );
    }

    #[test]
    fn acl_all_source_and_default_action_cover_unlisted_peers_and_forwarding() {
        let mut intent = intent();
        intent.acl_policy.as_mut().unwrap().rules[0].sources = vec![AclSource::All];

        let compiled = compile(&intent).unwrap();
        let acl = compiled.members[0]
            .network_config
            .acl
            .as_ref()
            .unwrap()
            .acl_v1
            .as_ref()
            .unwrap();
        let inbound = acl
            .chains
            .iter()
            .find(|chain| chain.chain_type == ChainType::Inbound as i32)
            .unwrap();
        assert!(inbound.rules[0].source_groups.is_empty());
        let forward = acl
            .chains
            .iter()
            .find(|chain| chain.chain_type == ChainType::Forward as i32)
            .unwrap();
        assert!(forward.rules.is_empty());
        assert_eq!(forward.default_action, Action::Drop as i32);
    }

    #[test]
    fn acl_addresses_compile_member_protocol_ports_and_rule_order_on_both_chains() {
        let mut intent = intent();
        let policy = intent.acl_policy.as_mut().unwrap();
        let mut deny = policy.rules[0].clone();
        deny.id = "deny-host".into();
        deny.action = AclAction::Deny;
        deny.destinations = vec![AclDestination::Address {
            cidrs: vec!["10.90.0.9/32".into(), "fd00:90::9/128".into()],
        }];
        deny.protocols[0].stateful = false;
        let mut allow = policy.rules[0].clone();
        allow.destinations = vec![AclDestination::Address {
            cidrs: vec!["10.90.0.0/24".into(), "fd00:90::/64".into()],
        }];
        allow.protocols[0].ports = vec!["443".into(), "8000-8010".into()];
        policy.rules = vec![deny, allow];
        for member in compile(&intent).unwrap().members {
            for chain in member.network_config.acl.unwrap().acl_v1.unwrap().chains {
                assert_eq!(chain.rules.len(), 2);
                let deny = &chain.rules[0];
                let allow = &chain.rules[1];
                assert_eq!(deny.action(), Action::Drop);
                assert_eq!(allow.action(), Action::Allow);
                assert!(deny.priority > allow.priority);
                assert_eq!(allow.protocol(), Protocol::Tcp);
                assert_eq!(allow.ports, ["443", "8000-8010"]);
                assert_eq!(allow.destination_ips, ["10.90.0.0/24", "fd00:90::/64"]);
                assert_eq!(deny.destination_ips, ["10.90.0.9/32", "fd00:90::9/128"]);
                assert_eq!(allow.source_groups, [member_group_name(Uuid::from_u128(2))]);
                assert_eq!(chain.default_action(), Action::Drop);
            }
        }
    }

    #[test]
    fn device_defaults_follow_explicit_rules_and_do_not_change_network_defaults() {
        for global in [AclAction::Allow, AclAction::Deny] {
            let mut intent = intent();
            let policy = intent.acl_policy.as_mut().unwrap();
            policy.default_action = global;
            policy
                .member_defaults
                .insert(Uuid::from_u128(1), AclAction::Allow);
            policy
                .member_defaults
                .insert(Uuid::from_u128(2), AclAction::Deny);
            for member in compile(&intent).unwrap().members {
                for chain in member.network_config.acl.unwrap().acl_v1.unwrap().chains {
                    assert_eq!(chain.default_action(), core_action(global));
                    let defaults: Vec<_> = chain
                        .rules
                        .iter()
                        .filter(|rule| rule.name.starts_with("member-default:"))
                        .collect();
                    assert_eq!(defaults.len(), 2);
                    assert_eq!(defaults[0].action(), Action::Allow);
                    assert_eq!(defaults[1].action(), Action::Drop);
                    assert_eq!(
                        defaults[0].source_groups,
                        [member_group_name(Uuid::from_u128(1))]
                    );
                    assert_eq!(
                        defaults[1].source_groups,
                        [member_group_name(Uuid::from_u128(2))]
                    );
                    assert_ne!(defaults[0].priority, defaults[1].priority);
                    for rule in defaults {
                        assert_eq!(rule.protocol(), Protocol::Any);
                        assert!(rule.destination_ips.is_empty() && rule.ports.is_empty());
                        for explicit in chain
                            .rules
                            .iter()
                            .filter(|rule| !rule.name.starts_with("member-default:"))
                        {
                            assert!(explicit.priority > rule.priority);
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn device_defaults_reject_other_network_members_and_legacy_policy_still_roundtrips() {
        let old = r#"{"default_action":"allow","rules":[]}"#;
        let policy: AclPolicy = serde_json::from_str(old).unwrap();
        assert!(policy.member_defaults.is_empty());
        assert_eq!(serde_json::to_string(&policy).unwrap(), old);
        let mut intent = intent();
        intent
            .acl_policy
            .as_mut()
            .unwrap()
            .member_defaults
            .insert(Uuid::from_u128(999), AclAction::Deny);
        assert!(matches!(
            compile(&intent),
            Err(CompileError::UnknownAclMember(_))
        ));
    }

    #[test]
    fn acl_all_destinations_cover_nodes_and_subnet_gateways() {
        let mut intent = intent();
        intent.acl_policy.as_mut().unwrap().rules[0].destinations = vec![AclDestination::All];
        for member in compile(&intent).unwrap().members {
            for chain in member.network_config.acl.unwrap().acl_v1.unwrap().chains {
                assert_eq!(chain.rules.len(), 1);
                assert!(chain.rules[0].destination_ips.is_empty());
            }
        }
    }

    #[test]
    fn acl_rejects_invalid_or_empty_address_targets() {
        for cidrs in [
            vec![],
            vec!["10.0.0.0/33".into()],
            vec!["fd00::/129".into()],
            vec!["not-an-ip".into()],
        ] {
            let mut intent = intent();
            intent.acl_policy.as_mut().unwrap().rules[0].destinations =
                vec![AclDestination::Address { cidrs }];
            assert!(compile(&intent).is_err());
        }
    }

    #[test]
    fn validation_rejects_duplicate_devices_and_inconsistent_credentials() {
        let mut duplicate_device = intent();
        duplicate_device.members[1].device_id = duplicate_device.members[0].device_id.clone();
        let error = compile(&duplicate_device).unwrap_err();
        assert!(matches!(error, CompileError::DuplicateDevice(_)));

        let mut reusable = intent();
        reusable.credentials[0].grant.reusable = true;
        let error = compile(&reusable).unwrap_err();
        assert!(matches!(
            error,
            CompileError::InvalidMemberCredential { .. }
        ));

        let mut missing_group = intent();
        missing_group.credentials[0].grant.acl_groups.clear();
        let error = compile(&missing_group).unwrap_err();
        assert!(matches!(
            error,
            CompileError::InvalidMemberCredential { .. }
        ));

        let mut duplicate_secret = intent();
        duplicate_secret.credentials[1].secret = duplicate_secret.credentials[0].secret.clone();
        assert!(matches!(
            compile(&duplicate_secret),
            Err(CompileError::InvalidMemberCredential { .. })
        ));
    }

    #[test]
    fn validation_rejects_bad_network_data_and_acl_references() {
        let mut bad_cidr = intent();
        bad_cidr.credentials[0].grant.allowed_proxy_cidrs = vec!["not-a-cidr".to_owned()];
        assert!(matches!(
            compile(&bad_cidr),
            Err(CompileError::InvalidCidr(_))
        ));

        let mut cidr_with_host_bits = intent();
        cidr_with_host_bits.credentials[0].grant.allowed_proxy_cidrs =
            vec!["10.90.0.1/24".to_owned()];
        assert!(matches!(
            compile(&cidr_with_host_bits),
            Err(CompileError::InvalidCidr(_))
        ));

        let mut bad_ip = intent();
        bad_ip.members[0].virtual_ipv4 = Some("192.168.1.1".to_owned());
        assert!(matches!(
            compile(&bad_ip),
            Err(CompileError::InvalidMemberIp { .. })
        ));

        let mut bad_acl = intent();
        bad_acl.acl_policy.as_mut().unwrap().rules[0].destinations = vec![AclDestination::Member {
            member_id: Uuid::from_u128(999),
        }];
        assert!(matches!(
            compile(&bad_acl),
            Err(CompileError::UnknownAclMember(_))
        ));

        let mut bad_group = intent();
        bad_group.acl_policy.as_mut().unwrap().rules[0].sources = vec![AclSource::Group {
            name: "ungranted".to_owned(),
        }];
        assert!(matches!(
            compile(&bad_group),
            Err(CompileError::UnknownAclGroup(_))
        ));
    }

    #[test]
    fn validation_uses_runtime_credential_identity_rules() {
        let mut invalid_secret = intent();
        invalid_secret.credentials[0].secret = "not-a-private-key".to_owned();
        assert!(matches!(
            compile(&invalid_secret),
            Err(CompileError::InvalidMemberCredential { .. })
        ));

        let mut noncanonical_id = intent();
        noncanonical_id.credentials[0].id = " temporary".to_owned();
        assert!(matches!(
            compile(&noncanonical_id),
            Err(CompileError::InvalidMemberCredential { .. })
        ));

        let mut noncanonical_secret = intent();
        noncanonical_secret.credentials[0].secret =
            format!(" {}", noncanonical_secret.credentials[0].secret);
        assert!(matches!(
            compile(&noncanonical_secret),
            Err(CompileError::InvalidMemberCredential { .. })
        ));

        let mut duplicate_public_key = intent();
        let original = base64::engine::general_purpose::STANDARD
            .decode(&duplicate_public_key.credentials[0].secret)
            .unwrap();
        let mut equivalent = original;
        equivalent[0] ^= 0b0000_0111;
        duplicate_public_key.credentials[1].secret = BASE64_STANDARD.encode(equivalent);
        assert!(matches!(
            compile(&duplicate_public_key),
            Err(CompileError::InvalidMemberCredential { .. })
        ));
    }

    #[test]
    fn central_members_default_to_independent_dual_stack_udp_listeners() {
        let mut intent = intent();
        intent.prefer_ipv6 = true;
        intent.members[1].config_override = Some(NetworkConfig {
            mtu: Some(1300),
            listener_urls: vec![String::new()],
            ..Default::default()
        });

        for member in compile(&intent).unwrap().members {
            assert_eq!(member.network_config.listener_urls, vec!["udp://0.0.0.0:0"]);
            let normalized =
                CoreInstanceConfig::from_toml(&member.network_config.gen_config().unwrap())
                    .unwrap();
            let listeners = normalized.connectivity.listeners.unwrap();
            assert_eq!(listeners.urls, vec!["udp://0.0.0.0:0".parse().unwrap()]);
            assert!(listeners.enable_ipv6);
            assert!(normalized.connectivity.direct.prefer_ipv6);
        }
    }

    #[test]
    fn automatic_listeners_respect_member_p2p_and_ipv6_settings() {
        let mut intent = intent();
        intent.prefer_ipv6 = true;
        intent.members[1].config_override = Some(NetworkConfig {
            disable_ipv6: Some(true),
            ..Default::default()
        });
        intent.members[0].config_override = Some(NetworkConfig {
            disable_p2p: Some(true),
            ..Default::default()
        });

        let compiled = compile(&intent).unwrap();
        let v4_only = &compiled.members[0].network_config;
        assert_eq!(v4_only.listener_urls, vec!["udp://0.0.0.0:0"]);
        let normalized = CoreInstanceConfig::from_toml(&v4_only.gen_config().unwrap()).unwrap();
        assert!(!normalized.connectivity.listeners.unwrap().enable_ipv6);
        assert!(compiled.members[1].network_config.listener_urls.is_empty());
        assert_eq!(compiled.members[1].network_config.disable_p2p, Some(true));
    }

    #[test]
    fn explicit_listener_ports_are_preserved_per_member() {
        let mut intent = intent();
        intent.members[1].config_override = Some(NetworkConfig {
            listener_urls: vec!["udp://0.0.0.0:22020".to_owned()],
            ..Default::default()
        });

        let compiled = compile(&intent).unwrap();
        assert_eq!(
            compiled.members[0].network_config.listener_urls,
            vec!["udp://0.0.0.0:22020"]
        );
        assert_eq!(
            compiled.members[1].network_config.listener_urls,
            vec!["udp://0.0.0.0:0"]
        );
    }

    #[test]
    fn global_prefer_ipv6_is_inherited_unless_a_member_explicitly_overrides_it() {
        let mut intent = intent();
        intent.prefer_ipv6 = true;
        let compiled = compile(&intent).unwrap();
        assert!(
            compiled
                .members
                .iter()
                .all(|member| { member.network_config.prefer_ipv6 == Some(true) })
        );

        intent.members[1].config_override = Some(NetworkConfig {
            mtu: Some(1300),
            ..Default::default()
        });
        let compiled = compile(&intent).unwrap();
        let permanent = compiled
            .members
            .iter()
            .find(|member| member.device_id == "device-a")
            .unwrap();
        assert_eq!(permanent.network_config.prefer_ipv6, Some(true));
        assert_eq!(permanent.network_config.mtu, Some(1300));

        intent.members[1]
            .config_override
            .as_mut()
            .unwrap()
            .prefer_ipv6 = Some(false);
        let compiled = compile(&intent).unwrap();
        let permanent = compiled
            .members
            .iter()
            .find(|member| member.device_id == "device-a")
            .unwrap();
        let temporary = compiled
            .members
            .iter()
            .find(|member| member.device_id == "device-b")
            .unwrap();
        assert_eq!(permanent.network_config.prefer_ipv6, Some(false));
        assert_eq!(permanent.network_config.mtu, Some(1300));
        assert_eq!(temporary.network_config.prefer_ipv6, Some(true));
    }

    #[test]
    fn member_override_cannot_replace_central_identity_or_authorization() {
        let mut intent = intent();
        intent.members[1].config_override = Some(NetworkConfig {
            enable_exit_node: Some(true),
            mtu: Some(1300),
            network_name: Some("tampered".to_owned()),
            network_secret: Some("tampered".to_owned()),
            hostname: Some("tampered".to_owned()),
            virtual_ipv4: Some("192.168.1.1".to_owned()),
            dhcp_ipv4_cidr: Some("192.168.100.0/24".to_owned()),
            dhcpv6: Some(true),
            dhcp_ipv6_cidr: Some("fd12::/64".to_owned()),
            managed_credentials: Vec::new(),
            acl: None,
            ..Default::default()
        });

        let compiled = compile(&intent).unwrap();
        let permanent = compiled
            .members
            .iter()
            .find(|member| member.device_id == "device-a")
            .unwrap();
        assert_eq!(permanent.network_config.enable_exit_node, Some(true));
        assert_eq!(permanent.network_config.mtu, Some(1300));
        assert_eq!(
            permanent.network_config.network_name.as_deref(),
            Some("engineering")
        );
        assert_eq!(
            permanent.network_config.network_secret.as_deref(),
            Some("network-secret")
        );
        assert_eq!(
            permanent.network_config.hostname.as_deref(),
            Some("device-a")
        );
        assert_eq!(
            permanent.network_config.virtual_ipv4.as_deref(),
            Some("10.42.0.1")
        );
        assert_eq!(permanent.network_config.managed_credentials.len(), 2);
        assert_eq!(permanent.network_config.dhcp_ipv4_cidr, None);
        assert_eq!(permanent.network_config.dhcpv6, None);
        assert_eq!(permanent.network_config.dhcp_ipv6_cidr, None);
        assert!(permanent.network_config.acl.is_some());
    }

    #[test]
    fn adding_unreferenced_permanent_member_leaves_other_member_acl_unchanged() {
        let base_intent = intent();
        let before = compile(&base_intent).unwrap();
        let member_a_before = before
            .members
            .iter()
            .find(|member| member.device_id == "device-a")
            .unwrap()
            .network_config
            .clone();

        let new_member_id = Uuid::from_u128(3);
        let mut with_extra = base_intent.clone();
        with_extra.members.push(member(3, "device-c", None));

        let after_unreferenced = compile(&with_extra).unwrap();
        let member_a_after = after_unreferenced
            .members
            .iter()
            .find(|member| member.device_id == "device-a")
            .unwrap();
        assert_eq!(
            member_a_after.network_config, member_a_before,
            "adding an unreferenced permanent member must not alter other members' compiled config"
        );

        let mut with_reference = with_extra;
        with_reference
            .acl_policy
            .as_mut()
            .unwrap()
            .rules
            .push(AclRule {
                id: "allow-c-to-a".to_owned(),
                name: "Allow C to A".to_owned(),
                enabled: true,
                action: AclAction::Allow,
                sources: vec![AclSource::Member {
                    member_id: new_member_id,
                }],
                destinations: vec![AclDestination::Member {
                    member_id: Uuid::from_u128(1),
                }],
                protocols: vec![AclProtocolTarget {
                    protocol: AclProtocol::Tcp,
                    ports: vec!["443".to_owned()],
                    stateful: true,
                }],
            });

        let after_referenced = compile(&with_reference).unwrap();
        let member_a_referenced = after_referenced
            .members
            .iter()
            .find(|member| member.device_id == "device-a")
            .unwrap();
        let declares = &member_a_referenced
            .network_config
            .acl
            .as_ref()
            .unwrap()
            .acl_v1
            .as_ref()
            .unwrap()
            .group
            .as_ref()
            .unwrap()
            .declares;
        let declared_names: HashSet<&str> = declares
            .iter()
            .map(|identity| identity.group_name.as_str())
            .collect();
        assert!(declared_names.contains(member_group_name(Uuid::from_u128(1)).as_str()));
        assert!(declared_names.contains(member_group_name(new_member_id).as_str()));
    }
}
