import { v4 as uuidv4 } from 'uuid'
import {
  NetworkConfig as NetworkConfigPb,
  NetworkingMethod,
  type NetworkPeerConfig,
  type NetworkConfig as ProtoNetworkConfig,
  type PortForwardConfig,
  type VpnPortalClientConfig,
  type VpnPortalConfig,
} from '../generated/proto/api_manage'
import { ScalarType } from '@protobuf-ts/runtime'
import { DnsRecordType, type DnsRecordRaw } from '../generated/proto/core_config'
import type { FlagMeta } from '../generated/proto/annotations'
import {
  VpnPortalClientState,
  VpnPortalInfo as VpnPortalInfoPb,
  type VpnPortalClientInfo,
  type VpnPortalInfo,
} from '../generated/proto/api_instance'
import {
  Action as AclAction,
  ChainType as AclChainType,
  Protocol as AclProtocol,
  type Acl,
  type AclV1,
  type Chain as AclChain,
  type GroupIdentity,
  type GroupInfo,
  type Rule as AclRule,
} from '../generated/proto/acl'
import {
  CompressionAlgoPb,
  Flags as FlagsPb,
  NatType,
  type PeerFeatureFlag,
  type Ipv6Inet,
  type SecureModeConfig,
} from '../generated/proto/common'
import { prepareNetworkConfigForProtoJson, preserveUnknownNetworkConfigFields } from './networkCompat'

export { AclAction, AclChainType, AclProtocol, CompressionAlgoPb, DnsRecordType, NatType, NetworkingMethod }
export { VpnPortalClientState }
export type { Acl, AclChain, AclRule, AclV1, GroupIdentity, GroupInfo, NetworkPeerConfig, PeerFeatureFlag, PortForwardConfig, SecureModeConfig, VpnPortalClientConfig, VpnPortalClientInfo, VpnPortalConfig, VpnPortalInfo }

export const PEER_PROTOCOLS: { [proto: string]: number } = {
  tcp: 11010,
  udp: 11010,
  wg: 11011,
  ws: 11011,
  wss: 11012,
  quic: 11012,
  faketcp: 11013,
  http: 80,
  https: 443,
  txt: 0,
  srv: 0,
}

// 配置 JSON 与 Rust Serde 一致，会对 repeated 包装消息做透明展开；直接从协议类型推导，避免重复手写字段。
type ConfigJson<T> = T extends { items: Array<infer Item> }
  ? ConfigJson<Item>[]
  : T extends DnsRecordRaw
    ? ConfigJson<Omit<T, 'type'>>
      & { type: DnsRecordType | keyof typeof DnsRecordType }
    : T extends object ? { [Key in keyof T]: ConfigJson<T[Key]> } : T

export type DnsConfig = ConfigJson<NonNullable<ProtoNetworkConfig['dns']>>
export type DnsRecord = ConfigJson<DnsRecordRaw>

export type NetworkConfig = Omit<
  ProtoNetworkConfig,
  | 'instance_id'
  | 'instance_recv_bps_limit'
  | 'foreign_relay_bps_limit'
  | 'mtu'
  | 'networking_method'
  | 'dns'
> & {
  instance_id: string
  dns?: DnsConfig
  mtu: number | null
  instance_recv_bps_limit: number | string | null
  foreign_relay_bps_limit?: number | string | null
  networking_method: NetworkingMethod | string
  // 仅用于表单：管理员签发的临时节点接入凭证；提交时会写入 secure_mode.local_private_key 并清空 network_secret（等价于 CLI `--credential`）。
  credential_secret?: string
}

export type NormalizedAclV1 = AclV1 & {
  group: GroupInfo
}

const UINT64_MAX = (1n << 64n) - 1n

interface NetworkingConfigFields {
  peer_urls: string[]
  peers?: NetworkPeerConfig[]
  public_server_url?: string
  networking_method?: NetworkingMethod | string
}

interface NetworkingMethodOptions {
  fillPeerUrlsFromPeers?: boolean
}

function emptyGroupInfo(): GroupInfo {
  return {
    declares: [],
    members: [],
  }
}

function emptyAcl(): Acl {
  return {
    acl_v1: {
      group: emptyGroupInfo(),
      chains: [],
    },
  }
}

// 带有注解的 `common.Flags` 字段元数据。
interface AnnotatedFlag {
  // 管理端 API 使用的字段名。
  field: string
  // 协议定义中是否为布尔类型。
  boolean: boolean
  meta: FlagMeta
}

const annotatedFlags: AnnotatedFlag[] = FlagsPb.fields.flatMap((flag) => {
  const meta = flag.options?.['easytier.flag'] as FlagMeta | undefined
  if (!meta) return []

  return [{
    field: meta.api?.field ?? flag.name,
    boolean: flag.kind === 'scalar' && flag.T === ScalarType.BOOL,
    meta,
  }]
})

// 按字段注解还原其默认布尔值（处理 API 取反语义）。
function declaredValue(flag: AnnotatedFlag): boolean {
  const declared = flag.meta.default === 'true'

  return flag.meta.api?.negate ? !declared : declared
}

// 返回未显式配置时该开关实际生效的默认值，避免表单将未设置项误显示为关闭。
export function defaultFlagValue(field: keyof NetworkConfig): boolean {
  const flag = annotatedFlags.find((flag) => flag.field === field)

  return flag ? declaredValue(flag) : false
}

// 判断管理端 API 是否承载该字段，确保表单变更能传递到后端。
export function apiCarries(field: string): boolean {
  return NetworkConfigPb.fields.some((declared) => declared.name === field)
}

// 按协议声明顺序返回可供表单勾选的布尔开关（排除已废弃项及 API 未承载项）。
export function formFlags(): { field: keyof NetworkConfig; help: string }[] {
  return annotatedFlags
    .filter((flag) => flag.boolean && !flag.meta.deprecated && apiCarries(flag.field))
    .map((flag) => ({ field: flag.field as keyof NetworkConfig, help: `${flag.field}_help` }))
}

// 构造所有布尔开关的协议默认值映射。
function newFlagValues(): Record<string, boolean> {
  const values: Record<string, boolean> = {}
  for (const flag of annotatedFlags) {
    if (flag.boolean) values[flag.field] = declaredValue(flag)
  }

  return values
}

export function DEFAULT_NETWORK_CONFIG(): NetworkConfig {
  return {
    ...NetworkConfigPb.create(),
    dns: undefined,

    instance_id: uuidv4(),

    dhcp: true,
    virtual_ipv4: '',
    network_length: 24,
    network_name: 'easytier',
    network_secret: '',
    credential_file: '',

    networking_method: NetworkingMethod.Manual,
    public_server_url: '',
    peer_urls: [],

    proxy_cidrs: [],

    advanced_settings: false,

    listener_urls: [
      'tcp://0.0.0.0:11010',
      'udp://0.0.0.0:11010',
      'wg://0.0.0.0:11011',
    ],
    ...newFlagValues(),
    dev_name: '',

    use_smoltcp: false,
    disable_ipv6: false,
    prefer_ipv6: false,
    ipv6_public_addr_auto: false,
    enable_relay_network_whitelist: false,
    relay_network_whitelist: [],
    enable_manual_routes: false,
    routes: [],
    exit_nodes: [],
    enable_socks5: false,
    socks5_port: 1080,
    mtu: null,
    instance_recv_bps_limit: null,
    foreign_relay_bps_limit: undefined,
    mapped_listeners: [],
    port_forwards: [],
    acl: emptyAcl(),
  }
}

function cleanPeerUrls(urls: string[] | undefined): string[] {
  return (urls ?? []).map((url) => url.trim()).filter((url) => url.length > 0)
}

function cleanNetworkPeers(peers: NetworkPeerConfig[] | undefined): NetworkPeerConfig[] {
  return (peers ?? [])
    .map((peer) => ({
      ...peer,
      uri: peer.uri.trim(),
    }))
    .filter((peer) => peer.uri.length > 0)
}

function peersFromUrls(urls: string[], existingPeers: NetworkPeerConfig[]): NetworkPeerConfig[] {
  const peersByUri = new Map<string, NetworkPeerConfig>()
  for (const peer of existingPeers) {
    if (!peersByUri.has(peer.uri)) {
      peersByUri.set(peer.uri, peer)
    }
  }

  return urls.map((uri) => ({
    ...(peersByUri.get(uri) ?? {}),
    uri,
  }))
}

export function ensureAclRuleLists(rule: AclRule): AclRule {
  rule.ports ??= []
  rule.source_ips ??= []
  rule.destination_ips ??= []
  rule.source_ports ??= []
  rule.source_groups ??= []
  rule.destination_groups ??= []
  return rule
}

export function ensureAclChain(chain: AclChain): AclChain {
  chain.rules ??= []
  chain.rules.forEach(ensureAclRuleLists)
  return chain
}

export function ensureGroupInfo(group: GroupInfo): GroupInfo {
  group.declares ??= []
  group.members ??= []
  return group
}

export function ensureAclV1(acl: Acl): NormalizedAclV1 {
  acl.acl_v1 ??= { chains: [], group: emptyGroupInfo() }
  acl.acl_v1.chains ??= []
  acl.acl_v1.chains.forEach(ensureAclChain)
  acl.acl_v1.group = ensureGroupInfo(acl.acl_v1.group ?? emptyGroupInfo())
  return acl.acl_v1 as NormalizedAclV1
}

function normalizeAcl(acl: Acl | undefined): Acl {
  const source = acl ?? emptyAcl()
  const aclV1 = source.acl_v1 ?? { chains: [], group: emptyGroupInfo() }
  return {
    ...source,
    acl_v1: {
      ...aclV1,
      chains: (aclV1.chains ?? []).map((chain) => ({
        ...chain,
        rules: (chain.rules ?? []).map((rule) => ({ ...ensureAclRuleLists({ ...rule }) })),
      })),
      group: ensureGroupInfo({
        ...(aclV1.group ?? emptyGroupInfo()),
        declares: aclV1.group?.declares ?? [],
        members: aclV1.group?.members ?? [],
      }),
    },
  }
}

function isGroupInfoEmpty(group: GroupInfo | undefined): boolean {
  return (group?.declares?.length ?? 0) === 0 && (group?.members?.length ?? 0) === 0
}

function isAclEmpty(acl: Acl | undefined): boolean {
  const aclV1 = acl?.acl_v1
  return !aclV1 || ((aclV1.chains?.length ?? 0) === 0 && isGroupInfoEmpty(aclV1.group))
}

function normalizeUint64ForInput(v: bigint | number | string | null | undefined): number | string | null {
  if (v == null) return null
  if (typeof v === 'number' && !Number.isSafeInteger(v)) return null

  try {
    const n = typeof v === 'bigint' ? v : BigInt(v)
    if (n < 0n || n > UINT64_MAX) return null
    return n <= BigInt(Number.MAX_SAFE_INTEGER) ? Number(n) : n.toString()
  } catch {
    return null
  }
}

function normalizeNumberForInput(v: number | string | null | undefined): number | null {
  if (v == null) return null
  const n = Number(v)
  return Number.isFinite(n) ? n : null
}

function toBackendUint64(v: number | bigint | string | null | undefined): bigint | undefined {
  if (v == null || v === '') return undefined
  if (typeof v === 'number' && !Number.isSafeInteger(v)) return undefined
  try {
    const n = typeof v === 'bigint' ? v : BigInt(v)
    return n >= 0n && n <= UINT64_MAX ? n : undefined
  } catch {
    return undefined
  }
}

function applyNetworkingMethod(
  config: NetworkingConfigFields,
  options: NetworkingMethodOptions = {},
): void {
  const existingPeers = cleanNetworkPeers(config.peers)
  config.peer_urls = cleanPeerUrls(config.peer_urls)
  if (options.fillPeerUrlsFromPeers && config.peer_urls.length === 0 && existingPeers.length > 0) {
    config.peer_urls = existingPeers.map((peer) => peer.uri)
  }

  const publicServerUrl = config.public_server_url?.trim() ?? ''
  const networkingMethod = config.networking_method ?? NetworkingMethod.Manual

  switch (networkingMethod) {
    case NetworkingMethod.PublicServer:
      config.peer_urls = publicServerUrl
        ? [publicServerUrl]
        : (options.fillPeerUrlsFromPeers ? existingPeers.map((peer) => peer.uri) : [])
      break
    case NetworkingMethod.Manual:
      break
    case NetworkingMethod.Standalone:
    default:
      config.peer_urls = []
      break
  }

  config.networking_method = NetworkingMethod.Manual
  config.public_server_url = ''
  config.peers = peersFromUrls(config.peer_urls, existingPeers)
}

export function normalizeNetworkConfig(config: NetworkConfig): NetworkConfig {
  const { dns, ...protoConfig } = prepareNetworkConfigForProtoJson(config)
  const normalized = NetworkConfigPb.fromJson(protoConfig as any, {
    ignoreUnknownFields: true,
  }) as unknown as NetworkConfig
  normalized.dns = dns

  applyNetworkingMethod(normalized, { fillPeerUrlsFromPeers: true })
  normalized.mtu = normalizeNumberForInput(normalized.mtu)
  normalized.instance_recv_bps_limit = normalizeUint64ForInput(
    normalized.instance_recv_bps_limit as any,
  )
  if (normalized.foreign_relay_bps_limit !== undefined) {
    normalized.foreign_relay_bps_limit = normalizeUint64ForInput(normalized.foreign_relay_bps_limit)
  }
  normalized.proxy_cidrs ??= []
  normalized.prefer_ipv6 ??= false
  normalized.listener_urls ??= []
  normalized.relay_network_whitelist ??= []
  normalized.routes ??= []
  normalized.exit_nodes ??= []
  normalized.mapped_listeners ??= []
  normalized.port_forwards ??= []
  if (normalized.vpn_portal_config) {
    normalized.vpn_portal_config.clients ??= []
    normalized.vpn_portal_config.clients.forEach((client) => {
      client.groups ??= []
    })
  }
  normalized.acl = config.acl === undefined ? undefined : normalizeAcl(normalized.acl)

  // 凭证模式（无网络密钥，仅携带管理员签发私钥）映射到表单的 credential_secret 字段，而非暴露原始 secure_mode 私钥。
  normalized.credential_secret = config.credential_secret
  if (!normalized.network_secret && normalized.secure_mode?.local_private_key) {
    normalized.credential_secret ??= normalized.secure_mode.local_private_key
    normalized.secure_mode = { enabled: true }
  }

  return preserveUnknownNetworkConfigFields(config, normalized)
}

export function toBackendNetworkConfig(config: NetworkConfig): NetworkConfig {
  const { dns, ...protoConfig } = prepareNetworkConfigForProtoJson(config)
  const backend = NetworkConfigPb.fromJson(protoConfig as any, {
    ignoreUnknownFields: true,
  })

  applyNetworkingMethod(backend)
  backend.mtu = normalizeNumberForInput(config.mtu) ?? undefined
  backend.instance_recv_bps_limit = toBackendUint64(backend.instance_recv_bps_limit)
  backend.foreign_relay_bps_limit = toBackendUint64(backend.foreign_relay_bps_limit)
  if (config.acl === undefined || isAclEmpty(config.acl)) {
    backend.acl = undefined
  }

  // 将表单中的凭证字段转换为后端凭证身份结构：清空 network_secret 并将凭证写入 secure_mode.local_private_key，由节点自行推导公钥。
  const credentialSecret = (config.credential_secret ?? '').trim()
  if (credentialSecret) {
    backend.network_secret = undefined
    backend.secure_mode = { enabled: true, local_private_key: credentialSecret }
  }

  const json = NetworkConfigPb.toJson(backend, {
    useProtoFieldName: true,
  }) as unknown as NetworkConfig
  if (dns !== undefined) json.dns = dns
  // 包装消息的有无用于区分“继承默认”与“显式置空”，导出 JSON 时保留 values:[] 而非 protobuf 等价的 {}。
  for (const key of ['stun_servers', 'tcp_stun_servers', 'stun_servers_v6', 'tcp_whitelist', 'udp_whitelist'] as const) {
    const list = backend[key]
    if (list !== undefined) json[key] = { values: [...list.values] }
  }
  return preserveUnknownNetworkConfigFields(config, json)
}

// 中心化成员表单仅编辑可选覆盖项，需保持未设置的 prefer_ipv6（含 protobuf camelCase 形式）处于省略状态。
export function normalizeMemberNetworkConfig(config: NetworkConfig): NetworkConfig {
  const normalized = normalizeNetworkConfig(config)
  const raw = config as unknown as Record<string, unknown>
  if (raw.prefer_ipv6 == null && raw.preferIpv6 == null) {
    delete normalized.prefer_ipv6
  }
  return normalized
}

export function normalizeVpnPortalInfo(info: unknown): VpnPortalInfo {
  return VpnPortalInfoPb.fromJson(info as any, { ignoreUnknownFields: true })
}

export interface NetworkInstance {
  instance_id: string

  running: boolean
  error_msg: string

  detail?: NetworkInstanceRunningInfo
}

export interface NetworkInstanceRunningInfo {
  dev_name: string
  my_node_info: NodeInfo
  events: Array<string>,
  routes: Route[]
  peers: PeerInfo[]
  peer_route_pairs: PeerRoutePair[]
  running: boolean
  error_msg?: string
}

export interface Ipv4Addr {
  addr: number
}

export interface Ipv4Inet {
  address: Ipv4Addr
  network_length: number
}

export interface Ipv6Addr {
  part1: number
  part2: number
  part3: number
  part4: number
}

export interface Url {
  url: string
}

export interface NodeInfo {
  virtual_ipv4: Ipv4Inet,
  virtual_ipv6?: Ipv6Inet,
  hostname: string
  version: string
  ips: {
    public_ipv4: Ipv4Addr
    interface_ipv4s: Ipv4Addr[]
    public_ipv6: Ipv6Addr
    interface_ipv6s: Ipv6Addr[]
    listeners: {
      serialization: string
      scheme_end: number
      username_end: number
      host_start: number
      host_end: number
      host: any
      port?: number
      path_start: number
      query_start?: number
      fragment_start?: number
    }[]
  }
  stun_info: StunInfo
  listeners: Url[]
  peer_id: number
}

export interface StunInfo {
  udp_nat_type?: number | string
  tcp_nat_type?: number | string
  last_update_time?: number | string
}

export interface Route {
  peer_id: number
  ipv4_addr: Ipv4Inet | string | null
  next_hop_peer_id: number
  cost: number
  proxy_cidrs: string[]
  hostname: string
  stun_info?: StunInfo
  feature_flag?: PeerFeatureFlag
  inst_id: string
  version: string
}

export interface PeerInfo {
  peer_id: number
  conns: PeerConnInfo[]
  default_conn_id?: CommonUuid
}

export interface PeerConnInfo {
  fec?: import('../generated/proto/api_instance').PeerConnFecStats

  conn_id: string
  is_closed?: boolean
  my_peer_id: number
  is_client: boolean
  peer_id: number
  features: string[]
  tunnel?: TunnelInfo
  stats?: PeerConnStats
  loss_rate?: number | string
}

export interface PeerRoutePair {
  route: Route
  peer?: PeerInfo
}

export interface UrlPb {
  url: string
}

export interface TunnelInfo {
  tunnel_type: string
  local_addr: UrlPb
  remote_addr: UrlPb
}

export interface PeerConnStats {
  rx_bytes: number | string
  tx_bytes: number | string
  rx_packets: number | string
  tx_packets: number | string
  latency_us: number | string
}

export interface CommonUuid {
  part1?: number
  part2?: number
  part3?: number
  part4?: number
}

export const addRow = (rows: PortForwardConfig[]) => {
  rows.push({
    proto: 'tcp',
    bind_ip: '',
    bind_port: 65535,
    dst_ip: '',
    dst_port: 65535,
  })
}

export const removeRow = (index: number, rows: PortForwardConfig[]) => {
  rows.splice(index, 1)
}

export enum EventType {
  TunDeviceReady = 'TunDeviceReady', // string
  TunDeviceError = 'TunDeviceError', // string

  PeerAdded = 'PeerAdded', // number
  PeerRemoved = 'PeerRemoved', // number
  PeerConnAdded = 'PeerConnAdded', // PeerConnInfo
  PeerConnRemoved = 'PeerConnRemoved', // PeerConnInfo

  ListenerAdded = 'ListenerAdded', // any
  ListenerAddFailed = 'ListenerAddFailed', // any, string
  ListenerAcceptFailed = 'ListenerAcceptFailed', // any, string
  ConnectionAccepted = 'ConnectionAccepted', // string, string
  ConnectionError = 'ConnectionError', // string, string, string

  Connecting = 'Connecting', // any
  ConnectError = 'ConnectError', // string, string, string

  VpnPortalStarted = 'VpnPortalStarted', // string
  VpnPortalClientConnected = 'VpnPortalClientConnected', // string, string
  VpnPortalClientDisconnected = 'VpnPortalClientDisconnected', // string, string, string

  DhcpIpv6Changed = 'DhcpIpv6Changed',
  DhcpIpv6Conflicted = 'DhcpIpv6Conflicted',
  DhcpIpv4Changed = 'DhcpIpv4Changed', // ipv4 | null, ipv4 | null
  DhcpIpv4Conflicted = 'DhcpIpv4Conflicted', // ipv4 | null

  PortForwardAdded = 'PortForwardAdded', // PortForwardConfigPb

  ProxyCidrsUpdated = 'ProxyCidrsUpdated', // string[], string[]

  UdpBroadcastRelayStartResult = 'UdpBroadcastRelayStartResult', // { capture_backend?: string, error?: string }
}
