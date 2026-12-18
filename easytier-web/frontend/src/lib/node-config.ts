import { IPv4, IPv6 } from 'ip-num/IPNumber';
import { IPv4CidrRange, IPv6CidrRange } from 'ip-num/IPRange';

export type NodeConfigRecord = Record<string, unknown>;
export type NodeParameterIssue = {
  path: string;
  key: string;
  values?: Record<string, string | number>;
};

export const MAX_VPN_PORTAL_CLIENTS = 64;
export const UINT64_MAX = (1n << 64n) - 1n;
export const NODE_BOOLEAN_FLAGS = [
  'enable_udp_fec',
  'enable_udp_fec_kcp',
  'enable_udp_fec_quic',
  'enable_mss_clamp',
  'dhcpv6',
  'latency_first',
  'use_smoltcp',
  'disable_ipv6',
  'ipv6_public_addr_auto',
  'enable_kcp_proxy',
  'disable_kcp_input',
  'enable_quic_proxy',
  'disable_quic_input',
  'disable_p2p',
  'p2p_only',
  'lazy_p2p',
  'bind_device',
  'no_tun',
  'enable_exit_node',
  'relay_all_peer_rpc',
  'need_p2p',
  'multi_thread',
  'proxy_forward_by_system',
  'disable_encryption',
  'disable_tcp_hole_punching',
  'disable_udp_hole_punching',
  'enable_udp_broadcast_relay',
  'disable_upnp',
  'disable_sym_hole_punching',
  'enable_magic_dns',
  'enable_private_mode',
  'disable_relay_data',
  'prefer_peer_relay',
  'disable_relay_kcp',
  'disable_relay_quic',
  'enable_relay_foreign_network_kcp',
  'enable_relay_foreign_network_quic',
] as const;

export const ENCRYPTION_ALGORITHMS = ['aes-gcm', 'aes-256-gcm', 'chacha20', 'xor'] as const;
export const NODE_PROTOCOLS = ['tcp', 'udp', 'wg', 'quic', 'ws', 'wss', 'faketcp'] as const;

const encryptionAliases = new Set([
  ...ENCRYPTION_ALGORITHMS,
  'openssl-aes-gcm',
  'openssl-aes-256-gcm',
  'openssl-chacha20',
  'chacha20-poly1305',
]);

export function isConfigRecord(value: unknown): value is NodeConfigRecord {
  return !!value && typeof value === 'object' && !Array.isArray(value);
}

export function applyNodePatch(current: NodeConfigRecord, patch: NodeConfigRecord): NodeConfigRecord {
  const next = { ...current };
  for (const [key, value] of Object.entries(patch)) {
    if (value === undefined) {
      delete next[key];
    } else {
      next[key] = value;
    }
  }
  return next;
}

export function patchNodeRecord(current: unknown, patch: NodeConfigRecord): NodeConfigRecord {
  return applyNodePatch(isConfigRecord(current) ? current : {}, patch);
}

export function patchNodeRow(rows: unknown, index: number, patch: NodeConfigRecord): unknown[] {
  const next = Array.isArray(rows) ? [...rows] : [];
  next[index] = patchNodeRecord(next[index], patch);
  return next;
}

export function prepareNodeParametersForBackend(value: NodeConfigRecord): NodeConfigRecord {
  if (!Array.isArray(value.port_forwards)) {
    return { ...value };
  }
  const port_forwards = value.port_forwards.map(row => {
    if (!isConfigRecord(row)) return row;
    const next = { ...row };
    for (const key of ['bind_ip', 'dst_ip']) {
      const ip = next[key];
      if (typeof ip !== 'string' || !ip.includes(':') || ip.startsWith('[')) continue;
      try {
        IPv6.fromString(ip);
        next[key] = `[${ip}]`;
      } catch {
        // 无效草稿会由后续校验拦截。
      }
    }
    return next;
  });
  return { ...value, port_forwards };
}

export function nodeList(text: string): string[] {
  return [...new Set(text.split(/[\n,]+/).map(value => value.trim()).filter(Boolean))];
}

export function parseUint64Input(input: string): { valid: true; value?: string } | { valid: false } {
  const text = input.trim();
  if (!text) return { valid: true };
  if (!/^\d+$/.test(text)) return { valid: false };
  try {
    const value = BigInt(text);
    if (value > UINT64_MAX) return { valid: false };
    return { valid: true, value: value.toString() };
  } catch {
    return { valid: false };
  }
}

export class NodeParameterValidationError extends Error {
  constructor(public readonly issue: NodeParameterIssue) {
    super(issue.key);
    this.name = 'NodeParameterValidationError';
  }
}

const isPresent = (value: unknown) => value !== undefined && value !== null && value !== '';

const isValidIp = (value: unknown, ipv4Only = false): boolean => {
  if (typeof value !== 'string' || !value) return false;
  try {
    if (value.includes(':') && !ipv4Only) {
      IPv6.fromString(value);
    } else {
      IPv4.fromString(value);
    }
    return true;
  } catch {
    return false;
  }
};

const isValidCidr = (value: string, ipv4Only = false): boolean => {
  if (!/^[^/]+\/\d+$/.test(value)) return false;
  try {
    if (value.includes(':') && !ipv4Only) {
      IPv6CidrRange.fromCidr(value);
    } else {
      IPv4CidrRange.fromCidr(value);
    }
    return true;
  } catch {
    return false;
  }
};

const isIntegerInRange = (value: unknown, min: number, max: number): boolean =>
  typeof value === 'number' && Number.isInteger(value) && value >= min && value <= max;

const transportProtocols = new Set(['tcp:', 'udp:', 'wg:', 'quic:', 'ws:', 'wss:', 'faketcp:']);

const isValidUrl = (value: string): boolean => {
  try {
    const url = new URL(value);
    return (
      transportProtocols.has(url.protocol) &&
      !!url.hostname &&
      !url.username &&
      !url.password &&
      (!url.port || isIntegerInRange(Number(url.port), 0, 65535))
    );
  } catch {
    return false;
  }
};

const isValidSocket = (value: unknown): boolean => {
  if (typeof value !== 'string') return false;
  const match = /^(\[[^\]]+\]|[^:]+):(\d+)$/.exec(value);
  return !!match && isValidIp(match[1].replace(/^\[|\]$/g, '')) && isIntegerInRange(Number(match[2]), 0, 65535);
};

const isValidDnsZone = (value: string): boolean => {
  const zone = value.endsWith('.') ? value.slice(0, -1) : value;
  return (
    zone.length > 0 &&
    zone.length <= 253 &&
    zone
      .split('.')
      .every(label => label.length > 0 && label.length <= 63 && /^[A-Za-z0-9](?:[A-Za-z0-9-]*[A-Za-z0-9])?$/.test(label))
  );
};

const isValidPortSpec = (value: string): boolean => {
  const parts = value.split('-');
  return (
    parts.length <= 2 &&
    parts.every(part => /^\d+$/.test(part) && Number(part) <= 65535) &&
    (parts.length === 1 || Number(parts[0]) <= Number(parts[1]))
  );
};

const isValidStunEndpoint = (value: string): boolean => {
  if (!value || value.trim() !== value) return false;
  if (value.startsWith('txt:')) return isValidDnsZone(value.slice(4));
  if (isValidIp(value)) return true;
  const socket = /^(\[[^\]]+\]|[^:]+):(\d+)$/.exec(value);
  if (socket) {
    return (
      (isValidIp(socket[1].replace(/^\[|\]$/g, '')) || isValidDnsZone(socket[1])) &&
      isIntegerInRange(Number(socket[2]), 1, 65535)
    );
  }
  return isValidDnsZone(value);
};

const isValidSocksProxy = (value: string): boolean => {
  try {
    const url = new URL(value);
    return (
      url.protocol === 'socks5:' &&
      isValidIp(url.hostname.replace(/^\[|\]$/g, '')) &&
      !!url.port &&
      isIntegerInRange(Number(url.port), 1, 65535) &&
      !url.username &&
      !url.password &&
      !url.search &&
      !url.hash &&
      (!url.pathname || url.pathname === '/')
    );
  } catch {
    return false;
  }
};

export function validateNodeParameters(value: NodeConfigRecord): NodeParameterIssue[] {
  const issues: NodeParameterIssue[] = [];
  const addIssue = (path: string, key: string, values?: NodeParameterIssue['values']) =>
    issues.push({ path, key, values });

  for (const key of [
    ...NODE_BOOLEAN_FLAGS,
    'prefer_ipv6',
    'ipv6_public_addr_provider',
    'enable_relay_network_whitelist',
    'enable_manual_routes',
    'enable_socks5',
  ]) {
    if (isPresent(value[key]) && typeof value[key] !== 'boolean') {
      addIssue(key, 'errors.boolean');
    }
  }

  if (
    value.data_compress_algo !== undefined &&
    value.data_compress_algo !== null &&
    value.data_compress_algo !== 1 &&
    value.data_compress_algo !== 2 &&
    value.data_compress_algo !== 3 &&
    value.data_compress_algo !== 4
  ) {
    addIssue('data_compress_algo', 'errors.compression');
  }

  if (value.uplink !== undefined && value.uplink !== null) {
    const uplink = value.uplink;
    if (!isConfigRecord(uplink)) {
      addIssue('uplink', 'errors.object');
    } else {
      const mode = uplink.mode ?? 'auto';
      if (mode !== 'auto' && mode !== 'manual' && mode !== '') {
        addIssue('uplink.mode', 'errors.uplinkMode');
      }
      if (
        uplink.interfaces !== undefined &&
        (!Array.isArray(uplink.interfaces) || uplink.interfaces.some(name => typeof name !== 'string'))
      ) {
        addIssue('uplink.interfaces', 'errors.stringList');
      } else {
        const names = (uplink.interfaces ?? []) as string[];
        if (
          (mode === 'manual' && names.length === 0) ||
          ((mode === 'auto' || mode === '') && names.length > 0) ||
          names.some(name => !name || name.trim() !== name || /\p{Cc}/u.test(name)) ||
          new Set(names).size !== names.length
        ) {
          addIssue('uplink.interfaces', 'errors.uplinkInterfaces');
        }
      }
    }
  }

  for (const key of ['dev_name', 'instance_name', 'netns']) {
    if (
      isPresent(value[key]) &&
      (typeof value[key] !== 'string' ||
        /\p{Cc}/u.test(value[key] as string) ||
        (key === 'instance_name' && new TextEncoder().encode(value[key] as string).length > 255))
    ) {
      addIssue(key, 'errors.text');
    }
  }

  if (
    typeof value.netns === 'string' &&
    (value.netns.includes('/') ||
      ['.', '..'].includes(value.netns) ||
      value.netns !== value.netns.trim() ||
      new TextEncoder().encode(value.netns).length > 255)
  ) {
    addIssue('netns', 'errors.namespace');
  }

  if (
    isPresent(value.encryption_algorithm) &&
    (typeof value.encryption_algorithm !== 'string' ||
      !encryptionAliases.has(value.encryption_algorithm.toLowerCase()))
  ) {
    addIssue('encryption_algorithm', 'errors.encryption');
  }

  if (isPresent(value.default_protocol) && !(NODE_PROTOCOLS as readonly unknown[]).includes(value.default_protocol)) {
    addIssue('default_protocol', 'errors.transport');
  }

  if (
    value.tld_dns_zone !== undefined &&
    value.tld_dns_zone !== null &&
    (typeof value.tld_dns_zone !== 'string' || !isValidDnsZone(value.tld_dns_zone))
  ) {
    addIssue('tld_dns_zone', 'errors.dnsZone');
  }

  if (isPresent(value.socket_mark) && !isIntegerInRange(value.socket_mark, 0, 4294967295)) {
    addIssue('socket_mark', 'errors.range', { min: 0, max: 4294967295 });
  }

  if (
    isPresent(value.virtual_ipv6) &&
    (typeof value.virtual_ipv6 !== 'string' || !value.virtual_ipv6.includes(':') || !isValidCidr(value.virtual_ipv6))
  ) {
    addIssue('virtual_ipv6', 'errors.ipv6Cidr');
  }

  if (
    value.ipv6_public_addr_provider === true &&
    (typeof value.ipv6_public_addr_prefix !== 'string' ||
      !value.ipv6_public_addr_prefix.includes(':') ||
      !isValidCidr(value.ipv6_public_addr_prefix))
  ) {
    addIssue('ipv6_public_addr_prefix', 'errors.ipv6Cidr');
  }

  if (isPresent(value.mtu) && !isIntegerInRange(value.mtu, 400, 1380)) {
    addIssue('mtu', 'errors.range', { min: 400, max: 1380 });
  }

  for (const key of ['instance_recv_bps_limit', 'foreign_relay_bps_limit']) {
    if (!isPresent(value[key])) continue;
    const limit = value[key];
    if (
      (typeof limit !== 'string' && typeof limit !== 'number') ||
      (typeof limit === 'number' && (!Number.isSafeInteger(limit) || limit < 0)) ||
      !parseUint64Input(String(limit)).valid
    ) {
      addIssue(key, 'errors.uint64');
    }
  }

  const validateStringList = (key: string, validate?: (entry: string) => boolean, error = 'errors.text') => {
    if (value[key] === undefined || value[key] === null) return;
    if (!Array.isArray(value[key]) || (value[key] as unknown[]).some(entry => typeof entry !== 'string')) {
      addIssue(key, 'errors.stringList');
      return;
    }
    if (validate && (value[key] as string[]).some(entry => !validate(entry))) {
      addIssue(key, error);
    }
  };

  validateStringList('listener_urls', isValidUrl, 'errors.listenerUrl');
  validateStringList('mapped_listeners', isValidUrl, 'errors.listenerUrl');
  validateStringList(
    'proxy_cidrs',
    entry => {
      const parts = entry.split('->').map(part => part.trim());
      return parts.length <= 2 && parts.every(part => isValidCidr(part, true));
    },
    'errors.proxyCidr',
  );
  validateStringList('relay_network_whitelist');
  validateStringList(
    'routes',
    value.enable_manual_routes === true ? entry => isValidCidr(entry, true) : undefined,
    'errors.ipv4Cidr',
  );
  validateStringList('exit_nodes', entry => isValidIp(entry), 'errors.ip');

  for (const key of ['stun_servers', 'tcp_stun_servers', 'stun_servers_v6', 'tcp_whitelist', 'udp_whitelist']) {
    const wrapped = value[key];
    if (wrapped === undefined || wrapped === null) continue;
    if (!isConfigRecord(wrapped) || !Array.isArray(wrapped.values) || wrapped.values.some(entry => typeof entry !== 'string')) {
      addIssue(key, 'errors.optionalList');
      continue;
    }
    const validate = key.endsWith('whitelist') ? isValidPortSpec : isValidStunEndpoint;
    if (wrapped.values.some(entry => !validate(entry as string))) {
      addIssue(key, key.endsWith('whitelist') ? 'errors.portList' : 'errors.stunServer');
    }
  }

  if (
    value.socks5_proxy !== undefined &&
    value.socks5_proxy !== null &&
    (typeof value.socks5_proxy !== 'string' || (value.socks5_proxy !== '' && !isValidSocksProxy(value.socks5_proxy)))
  ) {
    addIssue('socks5_proxy', 'errors.socksUrl');
  }

  if (value.socks5_proxy == null && value.enable_socks5 === true && !isIntegerInRange(value.socks5_port, 1, 65535)) {
    addIssue('socks5_port', 'errors.range', { min: 1, max: 65535 });
  }

  if (value.port_forwards !== undefined && value.port_forwards !== null) {
    if (!Array.isArray(value.port_forwards)) {
      addIssue('port_forwards', 'errors.rows');
    } else {
      value.port_forwards.forEach((row, index) => {
        const path = `port_forwards.${index}`;
        if (!isConfigRecord(row)) {
          addIssue(path, 'errors.object');
          return;
        }
        if (row.proto !== 'tcp' && row.proto !== 'udp') {
          addIssue(`${path}.proto`, 'errors.protocol');
        }
        for (const key of ['bind_ip', 'dst_ip']) {
          const ip = row[key];
          if (typeof ip !== 'string' || !isValidIp(ip.replace(/^\[|\]$/g, ''))) {
            addIssue(`${path}.${key}`, 'errors.ip');
          }
        }
        for (const key of ['bind_port', 'dst_port']) {
          if (!isIntegerInRange(row[key], 1, 65535)) {
            addIssue(`${path}.${key}`, 'errors.range', { min: 1, max: 65535 });
          }
        }
      });
    }
  }

  if (value.vpn_portal_config !== undefined && value.vpn_portal_config !== null) {
    const portal = value.vpn_portal_config;
    if (!isConfigRecord(portal)) {
      addIssue('vpn_portal_config', 'errors.object');
    } else {
      if (isPresent(portal.enabled) && typeof portal.enabled !== 'boolean') {
        addIssue('vpn_portal_config.enabled', 'errors.boolean');
      }
      if (!isValidSocket(portal.wireguard_listen)) {
        addIssue('vpn_portal_config.wireguard_listen', 'errors.socket');
      }
      if (portal.clients !== undefined && !Array.isArray(portal.clients)) {
        addIssue('vpn_portal_config.clients', 'errors.rows');
      } else if (Array.isArray(portal.clients)) {
        if (portal.clients.length > MAX_VPN_PORTAL_CLIENTS) {
          addIssue('vpn_portal_config.clients', 'errors.rowLimit', { max: MAX_VPN_PORTAL_CLIENTS });
        }
        const names = new Set<string>();
        const addresses = new Set<string>();
        portal.clients.forEach((row, index) => {
          const path = `vpn_portal_config.clients.${index}`;
          if (!isConfigRecord(row)) {
            addIssue(path, 'errors.object');
            return;
          }
          if (typeof row.name !== 'string' || !/^[a-zA-Z0-9](?:[a-zA-Z0-9-]{0,61}[a-zA-Z0-9])?$/.test(row.name)) {
            addIssue(`${path}.name`, 'errors.clientName');
          } else if (names.has(row.name)) {
            addIssue(`${path}.name`, 'errors.duplicateName');
          } else {
            names.add(row.name);
          }

          if (typeof row.virtual_ip !== 'string' || !isValidCidr(row.virtual_ip, true)) {
            addIssue(`${path}.virtual_ip`, 'errors.clientIp');
          } else {
            const range = IPv4CidrRange.fromCidr(row.virtual_ip);
            const ip = IPv4.fromString(row.virtual_ip.split('/')[0]);
            const address = ip.toString();
            if (ip.getValue() === range.getFirst().getValue() || ip.getValue() === range.getLast().getValue()) {
              addIssue(`${path}.virtual_ip`, 'errors.clientIp');
            } else if (addresses.has(address)) {
              addIssue(`${path}.virtual_ip`, 'errors.duplicateIp');
            } else {
              addresses.add(address);
            }
          }

          if (row.groups !== undefined && (!Array.isArray(row.groups) || row.groups.some(group => typeof group !== 'string'))) {
            addIssue(`${path}.groups`, 'errors.stringList');
          }
        });
      }
    }
  }

  return issues;
}
