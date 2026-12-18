import { useState, type FormEvent } from 'react';
import { useTranslation } from 'react-i18next';
import { v4 as uuidv4 } from 'uuid';
import type {
  CentralNetworkDetail,
  CentralNetworkSettings,
  CentralNetworkTransport,
  GatewayInfo,
} from '../lib/api';
import { errorMessage as requestErrorMessage } from '../lib/hooks';
import i18next from '../lib/i18n';
import {
  ENCRYPTION_ALGORITHMS,
  NODE_PROTOCOLS,
  NodeParameterValidationError,
  validateNodeParameters,
} from '../lib/node-config';
import { Alert, Button, Field } from './ui';

// 保存校验错误键而非预翻译文本，切换界面语言时可动态重新翻译。
export class NetworkValidationError extends Error {
  constructor(
    public readonly key: string,
    public readonly values?: Record<string, string | number>,
  ) {
    super(key);
    this.name = 'NetworkValidationError';
  }
}

export const errorMessage = (error: unknown) =>
  error instanceof NodeParameterValidationError
    ? i18next.t(`node-config:${error.issue.key}`, error.issue.values)
    : error instanceof NetworkValidationError
      ? i18next.t(`networks:${error.key}`, error.values)
      : error instanceof TypeError || error instanceof SyntaxError
        ? i18next.t('networks:validation.invalidFormat')
        : requestErrorMessage(error);

export const splitList = (text: string) => [
  ...new Set(
    text
      .split(/[\s,]+/)
      .map(value => value.trim())
      .filter(Boolean),
  ),
];

export const networkMethodName = (method: string) =>
  ['Gateway', 'Manual', 'PublicServer', 'Standalone'].includes(method)
    ? i18next.t(`networks:methods.${method}`)
    : method;

export function NetworkSettingsForm({
  network,
  gateway,
  busy,
  onSave,
  onCancel,
}: {
  network?: CentralNetworkDetail;
  gateway?: GatewayInfo;
  busy: boolean;
  onSave: (settings: CentralNetworkSettings, secret?: string) => Promise<void>;
  onCancel?: () => void;
}) {
  const { t } = useTranslation('networks');
  const [name, setName] = useState(network?.display_name ?? '');
  const [identity, setIdentity] = useState(network?.network_name ?? '');
  const [cidr, setCidr] = useState(network?.virtual_cidr ?? '');
  const [method, setMethod] = useState(network?.networking_method ?? (gateway?.enabled ? 'Gateway' : 'Manual'));
  const [peers, setPeers] = useState((network?.peer_urls ?? []).join('\n'));
  const [gatewayListenersText, setGatewayListenersText] = useState((network?.gateway_listeners ?? []).join('\n'));
  const [gatewayPeersText, setGatewayPeersText] = useState<string | null>(null);
  const [server, setServer] = useState(network?.public_server_url ?? '');
  const [secure, setSecure] = useState(network?.secure_mode ?? gateway?.enabled ?? false);
  const [preferIpv6, setPreferIpv6] = useState(network?.prefer_ipv6 ?? false);
  const [transport, setTransport] = useState<CentralNetworkTransport>(() => ({ ...network?.transport }));
  const [rotate, setRotate] = useState(false);
  const [error, setError] = useState<unknown>(null);

  const defaultGatewayUrls = gateway?.peer_urls?.length
    ? gateway.peer_urls
    : gateway?.peer_url
      ? [gateway.peer_url]
      : [];
  const sharedGatewayListeners = gateway?.shared_listeners ?? [];

  // 未手动编辑时，已有网关网络保留已保存的对外端点，新建或切换为网关模式默认带入服务端参考端点。
  const effectiveGatewayPeersText =
    gatewayPeersText !== null
      ? gatewayPeersText
      : network?.networking_method === 'Gateway' && network.peer_urls.length > 0
        ? network.peer_urls.join('\n')
        : defaultGatewayUrls.join('\n');

  const appendGatewayListener = (listener: string) => {
    const existing = splitList(gatewayListenersText);
    if (!existing.includes(listener)) {
      setGatewayListenersText([...existing, listener].join('\n'));
    }
  };

  const changeTransport = <K extends keyof CentralNetworkTransport>(key: K, value: CentralNetworkTransport[K]) => {
    setTransport(current => {
      const next = { ...current };
      if (value === undefined) {
        delete next[key];
      } else {
        next[key] = value;
      }
      return next;
    });
  };

  const hasAdvancedTransport =
    transport.enable_kcp_proxy !== undefined ||
    transport.disable_kcp_input !== undefined ||
    transport.enable_quic_proxy !== undefined ||
    transport.disable_quic_input !== undefined ||
    transport.disable_encryption !== undefined ||
    transport.encryption_algorithm !== undefined ||
    transport.default_protocol !== undefined ||
    transport.tld_dns_zone !== undefined;

  const compressValue =
    transport.data_compress_algo === 2 || transport.data_compress_algo === 3 || transport.data_compress_algo === 4
      ? String(transport.data_compress_algo)
      : 'off';

  const toggleUdpFec = (enabled: boolean) => {
    setTransport(current => {
      const next = { ...current };
      if (enabled) {
        next.enable_udp_fec = true;
      } else {
        delete next.enable_udp_fec;
        delete next.enable_udp_fec_kcp;
        delete next.enable_udp_fec_quic;
      }
      return next;
    });
  };

  const renderTransportToggle = (
    key: Exclude<
      keyof CentralNetworkTransport,
      'data_compress_algo' | 'encryption_algorithm' | 'default_protocol' | 'tld_dns_zone'
    >,
    inverted = false,
  ) => {
    const current = transport[key];
    const selected = current === undefined ? 'inherit' : current !== inverted ? 'enabled' : 'disabled';
    const label = t(`transport.${key}`);
    return (
      <Field key={key} label={label}>
        <select
          aria-label={label}
          value={selected}
          disabled={busy}
          onChange={event =>
            changeTransport(
              key,
              event.target.value === 'inherit' ? undefined : (event.target.value === 'enabled') !== inverted,
            )
          }
        >
          <option value="inherit">{t('transport.inherit')}</option>
          <option value="disabled">{t('transport.disabled')}</option>
          <option value="enabled">{t('transport.enabled')}</option>
        </select>
      </Field>
    );
  };

  const handleSubmit = async (event: FormEvent) => {
    event.preventDefault();
    setError(null);
    const urls = splitList(peers);
    const gatewayListeners = splitList(gatewayListenersText);
    const gatewayPeers = splitList(effectiveGatewayPeersText);
    if (!name.trim()) {
      setError(new NetworkValidationError('validation.nameRequired'));
      return;
    }
    if (method === 'Gateway' && !gateway?.enabled) {
      setError(new NetworkValidationError('validation.gatewayDisabled'));
      return;
    }
    if (method === 'Gateway' && gatewayPeers.length === 0) {
      setError(new NetworkValidationError('validation.gatewayEndpointRequired'));
      return;
    }
    if (method === 'Manual' && urls.length === 0) {
      setError(new NetworkValidationError('validation.peerRequired'));
      return;
    }
    try {
      const issues = validateNodeParameters(transport as Record<string, unknown>);
      if (issues.length) throw new NodeParameterValidationError(issues[0]);
      if (method === 'Gateway') {
        for (const listener of gatewayListeners) {
          new URL(listener);
        }
      }
      for (const url of method === 'Gateway'
        ? gatewayPeers
        : method === 'Manual'
          ? urls
          : method === 'PublicServer'
            ? [server.trim()]
            : []) {
        if (!url) throw new NetworkValidationError('validation.serverRequired');
        new URL(url);
      }
      const nextSettings: CentralNetworkSettings = {
        display_name: name.trim(),
        network_name: identity.trim() || null,
        networking_method: method,
        public_server_url: method === 'PublicServer' ? server.trim() : null,
        peer_urls: method === 'Gateway' ? gatewayPeers : method === 'Manual' ? urls : [],
        virtual_cidr: cidr.trim() || null,
        secure_mode: secure,
        prefer_ipv6: preferIpv6,
        transport: { ...transport },
      };
      if (method === 'Gateway') {
        nextSettings.gateway_listeners = gatewayListeners;
      }
      await onSave(nextSettings, rotate ? uuidv4() : undefined);
      setRotate(false);
    } catch (failure) {
      setError(failure);
    }
  };

  return (
    <form onSubmit={handleSubmit} className="form-stack">
      {error !== null && <Alert tone="error">{errorMessage(error)}</Alert>}
      <div className="form-grid">
        <Field label={t('settings.name')}>
          <input
            aria-label={t('settings.name')}
            value={name}
            onChange={event => setName(event.target.value)}
            required
            maxLength={128}
            disabled={busy}
          />
        </Field>
        <Field label={t('settings.cidr')}>
          <input
            aria-label={t('settings.cidr')}
            value={cidr}
            onChange={event => setCidr(event.target.value)}
            className="mono"
            disabled={busy}
          />
        </Field>
      </div>
      <Field label={t('settings.method')}>
        <select
          aria-label={t('settings.method')}
          value={method}
          onChange={event => setMethod(event.target.value)}
          disabled={busy}
        >
          <option value="Gateway" disabled={!gateway?.enabled}>
            {t(gateway?.enabled ? 'methods.Gateway' : 'methods.gatewayDisabled')}
          </option>
          <option value="Manual">{t('methods.Manual')}</option>
          <option value="PublicServer">{t('methods.PublicServer')}</option>
          <option value="Standalone">{t('methods.Standalone')}</option>
        </select>
      </Field>
      {method === 'Gateway' && (
        <>
          <Field label={t('settings.gatewayListeners')}>
            <textarea
              aria-label={t('settings.gatewayListeners')}
              rows={3}
              value={gatewayListenersText}
              onChange={event => setGatewayListenersText(event.target.value)}
              placeholder="udp://0.0.0.0:22020&#10;tcp://[::]:22025"
              className="mono"
              disabled={busy}
            />
            {sharedGatewayListeners.length > 0 && (
              <div className="gateway-chip-row">
                <span className="helper">{t('settings.sharedListeners')}</span>
                {sharedGatewayListeners.map(listener => (
                  <button
                    key={listener}
                    type="button"
                    className="button ghost gateway-chip mono"
                    disabled={busy}
                    onClick={() => appendGatewayListener(listener)}
                  >
                    {listener}
                  </button>
                ))}
              </div>
            )}
          </Field>
          <Field label={t('settings.gatewayEndpoints')}>
            <textarea
              aria-label={t('settings.gatewayEndpoints')}
              rows={4}
              value={effectiveGatewayPeersText}
              onChange={event => setGatewayPeersText(event.target.value)}
              placeholder="udp://example.com:22020&#10;tcp://[2001:db8::1]:22025"
              className="mono"
              disabled={busy}
            />
            {defaultGatewayUrls.length > 0 && (
              <div className="gateway-chip-row">
                <button
                  type="button"
                  className="button ghost gateway-chip"
                  disabled={busy}
                  onClick={() => setGatewayPeersText(defaultGatewayUrls.join('\n'))}
                >
                  {t('settings.fillDefaultGatewayEndpoints')}
                </button>
              </div>
            )}
          </Field>
        </>
      )}
      {method === 'Manual' && (
        <Field label={t('settings.peers')}>
          <textarea
            aria-label={t('settings.peers')}
            rows={3}
            value={peers}
            onChange={event => setPeers(event.target.value)}
            className="mono"
            disabled={busy}
          />
        </Field>
      )}
      {method === 'PublicServer' && (
        <Field label={t('settings.server')}>
          <input
            aria-label={t('settings.server')}
            value={server}
            onChange={event => setServer(event.target.value)}
            required
            className="mono"
            disabled={busy}
          />
        </Field>
      )}
      <div className="settings-options">
        <label className="check-row">
          <input
            type="checkbox"
            checked={secure}
            onChange={event => setSecure(event.target.checked)}
            disabled={busy}
          />
          <span>{t('settings.secure')}</span>
        </label>
        <label className="check-row">
          <input
            type="checkbox"
            checked={preferIpv6}
            onChange={event => setPreferIpv6(event.target.checked)}
            disabled={busy}
          />
          <span>{t('settings.preferIpv6')}</span>
        </label>
        <label className="check-row">
          <input
            type="checkbox"
            checked={transport.enable_udp_fec === true}
            onChange={event => toggleUdpFec(event.target.checked)}
            disabled={busy}
          />
          <span>{t('transport.enable_udp_fec')}</span>
        </label>
        <label className="check-row">
          <input
            type="checkbox"
            checked={transport.enable_mss_clamp !== false}
            onChange={event => changeTransport('enable_mss_clamp', event.target.checked)}
            disabled={busy}
          />
          <span>{t('transport.enable_mss_clamp')}</span>
        </label>
      </div>
      {transport.enable_udp_fec === true && (
        <div className="settings-options fec-sub-options">
          <label className="check-row">
            <input
              type="checkbox"
              checked={transport.enable_udp_fec_kcp === true}
              onChange={event => changeTransport('enable_udp_fec_kcp', event.target.checked ? true : undefined)}
              disabled={busy}
            />
            <span>{t('transport.enable_udp_fec_kcp')}</span>
          </label>
          <label className="check-row">
            <input
              type="checkbox"
              checked={transport.enable_udp_fec_quic === true}
              onChange={event => changeTransport('enable_udp_fec_quic', event.target.checked ? true : undefined)}
              disabled={busy}
            />
            <span>{t('transport.enable_udp_fec_quic')}</span>
          </label>
        </div>
      )}
      <Field label={t('transport.data_compress_algo')}>
        <select
          aria-label={t('transport.data_compress_algo')}
          value={compressValue}
          disabled={busy}
          onChange={event =>
            changeTransport(
              'data_compress_algo',
              event.target.value === 'off' ? undefined : (Number(event.target.value) as 2 | 3 | 4),
            )
          }
        >
          <option value="off">{t('transport.disabled')}</option>
          <option value="2">{t('transport.zstd')}</option>
          <option value="4">LZ4</option>
          <option value="3">LZO</option>
        </select>
      </Field>
      <details className="advanced-fields" open={hasAdvancedTransport || undefined}>
        <summary>{t('transport.advanced')}</summary>
        <div className="form-grid" style={{ marginTop: 12 }}>
          {renderTransportToggle('enable_kcp_proxy')}
          {renderTransportToggle('disable_kcp_input', true)}
          {renderTransportToggle('enable_quic_proxy')}
          {renderTransportToggle('disable_quic_input', true)}
          {renderTransportToggle('disable_encryption', true)}
          {(['encryption_algorithm', 'default_protocol'] as const).map(key => (
            <Field key={key} label={t(`transport.${key}`)}>
              <select
                aria-label={t(`transport.${key}`)}
                value={transport[key] ?? 'inherit'}
                disabled={busy}
                onChange={event =>
                  changeTransport(key, event.target.value === 'inherit' ? undefined : event.target.value)
                }
              >
                <option value="inherit">{t('transport.inherit')}</option>
                {(key === 'encryption_algorithm' ? ENCRYPTION_ALGORITHMS : NODE_PROTOCOLS).map(option => (
                  <option key={option} value={option}>
                    {option}
                  </option>
                ))}
              </select>
            </Field>
          ))}
          <Field label={t('transport.tld_dns_zone_mode')}>
            <select
              aria-label={t('transport.tld_dns_zone_mode')}
              value={transport.tld_dns_zone === undefined ? 'inherit' : 'custom'}
              disabled={busy}
              onChange={event =>
                changeTransport(
                  'tld_dns_zone',
                  event.target.value === 'inherit' ? undefined : transport.tld_dns_zone || 'et.net.',
                )
              }
            >
              <option value="inherit">{t('transport.inherit')}</option>
              <option value="custom">{t('transport.custom')}</option>
            </select>
          </Field>
          {transport.tld_dns_zone !== undefined && (
            <Field label={t('transport.tld_dns_zone')}>
              <input
                aria-label={t('transport.tld_dns_zone')}
                value={transport.tld_dns_zone}
                required
                disabled={busy}
                onChange={event => changeTransport('tld_dns_zone', event.target.value)}
              />
            </Field>
          )}
        </div>
      </details>
      <details className="advanced-fields">
        <summary>{t('settings.identitySection')}</summary>
        <Field label={t('settings.identity')}>
          <input
            aria-label={t('settings.identity')}
            value={identity}
            onChange={event => setIdentity(event.target.value)}
            className="mono"
            disabled={busy}
          />
        </Field>
        {network && (
          <label className="check-row">
            <input
              type="checkbox"
              checked={rotate}
              onChange={event => setRotate(event.target.checked)}
              disabled={busy}
            />
            <span>{t('settings.rotate')}</span>
          </label>
        )}
      </details>
      <div className="form-actions">
        {onCancel && (
          <Button tone="ghost" type="button" onClick={onCancel} disabled={busy}>
            {t('actions.cancel')}
          </Button>
        )}
        <Button type="submit" busy={busy}>
          {t(network ? 'settings.save' : 'list.create')}
        </Button>
      </div>
    </form>
  );
}
