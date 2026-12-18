import { useEffect, useMemo, useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import type { UplinkInventoryLoader } from '../../../frontend-lib/src/modules/uplinkInventory';
import {
  ENCRYPTION_ALGORITHMS,
  isConfigRecord,
  MAX_VPN_PORTAL_CLIENTS,
  NODE_BOOLEAN_FLAGS,
  NODE_PROTOCOLS,
  nodeList,
  parseUint64Input,
  patchNodeRecord,
  patchNodeRow,
  validateNodeParameters,
  type NodeConfigRecord,
} from '../lib/node-config';
import { DnsParameters } from './DnsParameters';
import { Button, Field } from './ui';
import { UplinkInterfaces } from './UplinkInterfaces';

function TextDraft({
  value,
  onChange,
  multiline = false,
  busy = false,
  label,
  numeric = false,
}: {
  value: string;
  onChange: (text: string) => void;
  multiline?: boolean;
  busy?: boolean;
  label: string;
  numeric?: boolean;
}) {
  const [draft, setDraft] = useState(value);
  const focusedRef = useRef(false);

  useEffect(() => {
    if (!focusedRef.current) setDraft(value);
  }, [value]);

  const inputProps = {
    'aria-label': label,
    value: draft,
    disabled: busy,
    className: 'mono',
    onFocus: () => {
      focusedRef.current = true;
    },
    onBlur: () => {
      focusedRef.current = false;
      setDraft(value);
    },
    onChange: (event: React.ChangeEvent<HTMLInputElement | HTMLTextAreaElement>) => {
      setDraft(event.target.value);
      onChange(event.target.value);
    },
  };

  return multiline ? (
    <textarea {...inputProps} rows={3} spellCheck={false} />
  ) : (
    <input {...inputProps} inputMode={numeric ? 'numeric' : undefined} spellCheck={false} />
  );
}

const hasNonEmptyString = (value: unknown): boolean => typeof value === 'string' && value.length > 0;
const formatText = (value: unknown) => (value == null ? '' : String(value));
const formatList = (value: unknown) =>
  Array.isArray(value) ? value.filter(entry => typeof entry === 'string').join('\n') : '';
const parseIntegerDraft = (text: string): unknown =>
  !text.trim() ? undefined : /^\d+$/.test(text.trim()) ? Number(text) : text;

const NETWORK_TRANSPORT_FLAGS = new Set([
  'enable_udp_fec',
  'enable_udp_fec_kcp',
  'enable_udp_fec_quic',
  'enable_mss_clamp',
  'dhcpv6',
  'enable_kcp_proxy',
  'disable_kcp_input',
  'enable_quic_proxy',
  'disable_quic_input',
  'disable_encryption',
]);

const RELAY_FLAGS = new Set([
  'relay_all_peer_rpc',
  'disable_relay_data',
  'prefer_peer_relay',
  'disable_relay_kcp',
  'disable_relay_quic',
  'enable_relay_foreign_network_kcp',
  'enable_relay_foreign_network_quic',
]);

function OptionalListField({
  label,
  value,
  onChange,
  busy,
  error,
}: {
  label: string;
  value: unknown;
  onChange: (value: NodeConfigRecord | undefined) => void;
  busy: boolean;
  error?: string;
}) {
  const { t } = useTranslation('node-config');
  const [editingCustom, setEditingCustom] = useState(false);
  const values = isConfigRecord(value) && Array.isArray(value.values) ? value.values : [];
  const mode = value == null ? 'default' : editingCustom || values.length > 0 ? 'custom' : 'disabled';

  return (
    <div className="form-stack">
      <Field label={label} error={error}>
        <select
          aria-label={label}
          value={mode}
          disabled={busy}
          onChange={event => {
            const next = event.target.value;
            setEditingCustom(next === 'custom');
            onChange(
              next === 'default' ? undefined : patchNodeRecord(value, { values: next === 'disabled' ? [] : values }),
            );
          }}
        >
          <option value="default">{t('lists.default')}</option>
          <option value="disabled">{t('lists.disabled')}</option>
          <option value="custom">{t('lists.custom')}</option>
        </select>
      </Field>
      {mode === 'custom' && (
        <TextDraft
          label={t('lists.entries', { field: label })}
          value={formatList(values)}
          multiline
          busy={busy}
          onChange={text => onChange(patchNodeRecord(value, { values: nodeList(text) }))}
        />
      )}
    </div>
  );
}

function buildEnabledPortal(current: unknown): NodeConfigRecord {
  const portal = patchNodeRecord(current, { enabled: true });
  if (!portal.wireguard_listen) portal.wireguard_listen = '0.0.0.0:22022';
  if (!Array.isArray(portal.clients)) portal.clients = [];
  if (!portal.wireguard_private_key) {
    // 按 RFC 7748 对 Curve25519 私钥做位裁剪后再编码为 Base64。
    const key = crypto.getRandomValues(new Uint8Array(32));
    key[0] &= 248;
    key[31] = (key[31] & 127) | 64;
    portal.wireguard_private_key = btoa(String.fromCharCode(...key));
  }
  return portal;
}

export function NodeParameters({
  mode,
  value,
  onPatch,
  busy = false,
  loadUplinkInventory,
  onValidityChange,
  supportsUplinkSelection = true,
}: {
  mode: 'member' | 'instance';
  value: NodeConfigRecord;
  onPatch: (patch: NodeConfigRecord) => void;
  busy?: boolean;
  loadUplinkInventory?: UplinkInventoryLoader;
  onValidityChange?: (valid: boolean) => void;
  supportsUplinkSelection?: boolean;
}) {
  const { t } = useTranslation('node-config');
  const issues = useMemo(() => validateNodeParameters(value), [value]);
  const valid = issues.length === 0;

  useEffect(() => {
    onValidityChange?.(valid);
  }, [valid, onValidityChange]);

  const errorAt = (path: string) => {
    const issue = issues.find(item => item.path === path);
    return issue ? t(issue.key, issue.values) : undefined;
  };
  const fieldLabel = (key: string) => t(`fields.${key}`);

  const renderCheckbox = (key: string, defaultValue = false) => (
    <label className="check-row" key={key}>
      <input
        type="checkbox"
        checked={value[key] == null ? defaultValue : value[key] === true}
        onChange={event => onPatch({ [key]: event.target.checked })}
        disabled={busy}
      />
      <span>{fieldLabel(key)}</span>
      {errorAt(key) && (
        <span role="alert" className="field-error">
          {errorAt(key)}
        </span>
      )}
    </label>
  );

  const renderTextField = (key: string, numeric = false) => (
    <Field label={fieldLabel(key)} error={errorAt(key)}>
      <TextDraft
        label={fieldLabel(key)}
        value={formatText(value[key])}
        numeric={numeric}
        busy={busy}
        onChange={text =>
          onPatch({
            [key]: numeric
              ? parseIntegerDraft(text)
              : !text && ['tld_dns_zone', 'netns', 'dhcp_ipv4_cidr', 'dhcp_ipv6_cidr', 'instance_name'].includes(key)
                ? undefined
                : text,
          })
        }
      />
    </Field>
  );

  const renderListField = (key: string) => (
    <Field label={fieldLabel(key)} error={errorAt(key)}>
      <TextDraft
        label={fieldLabel(key)}
        value={formatList(value[key])}
        multiline
        busy={busy}
        onChange={text => onPatch({ [key]: nodeList(text) })}
      />
    </Field>
  );

  const renderRateField = (key: string) => (
    <Field key={key} label={fieldLabel(key)} error={errorAt(key)}>
      <TextDraft
        label={fieldLabel(key)}
        value={formatText(value[key])}
        numeric
        busy={busy}
        onChange={text => {
          const parsed = parseUint64Input(text);
          onPatch({ [key]: parsed.valid ? parsed.value : text });
        }}
      />
    </Field>
  );

  const renderEnumField = (key: string, options: readonly string[]) => (
    <Field label={fieldLabel(key)} error={errorAt(key)}>
      <select
        aria-label={fieldLabel(key)}
        value={formatText(value[key])}
        disabled={busy}
        onChange={event => onPatch({ [key]: event.target.value || undefined })}
      >
        <option value="">{t('compression.default')}</option>
        {options.map(option => (
          <option key={option} value={option}>
            {option}
          </option>
        ))}
        {hasNonEmptyString(value[key]) && !options.includes(String(value[key])) && (
          <option value={String(value[key])}>{String(value[key])}</option>
        )}
      </select>
    </Field>
  );

  const renderOptionalList = (key: string) => (
    <OptionalListField
      key={key}
      label={fieldLabel(key)}
      value={value[key]}
      onChange={next => onPatch({ [key]: next })}
      busy={busy}
      error={errorAt(key)}
    />
  );

  const socksMode = value.socks5_proxy == null ? 'port' : value.socks5_proxy === '' ? 'disabled' : 'custom';
  const uplink = isConfigRecord(value.uplink) ? value.uplink : undefined;
  const uplinkMode = uplink?.mode === 'manual' ? 'manual' : 'auto';
  const forwards = Array.isArray(value.port_forwards) ? value.port_forwards : [];
  const portal = isConfigRecord(value.vpn_portal_config) ? value.vpn_portal_config : undefined;
  const clients = Array.isArray(portal?.clients) ? portal.clients : [];
  const patchPortal = (patch: NodeConfigRecord) => onPatch({ vpn_portal_config: patchNodeRecord(portal, patch) });
  const patchClient = (index: number, patch: NodeConfigRecord) =>
    patchPortal({ clients: patchNodeRow(clients, index, patch) });

  return (
    <div className="node-parameters form-stack">
      <fieldset className="node-parameter-section form-stack" disabled={busy}>
        <legend>{t('sections.connection')}</legend>
        {mode === 'member' ? (
          <Field label={fieldLabel('prefer_ipv6')} error={errorAt('prefer_ipv6')}>
            <select
              aria-label={fieldLabel('prefer_ipv6')}
              value={value.prefer_ipv6 === true ? 'ipv6' : value.prefer_ipv6 === false ? 'default' : 'inherit'}
              onChange={event =>
                onPatch({
                  prefer_ipv6: event.target.value === 'inherit' ? undefined : event.target.value === 'ipv6',
                })
              }
            >
              <option value="inherit">{t('preference.inherit')}</option>
              <option value="ipv6">{t('preference.ipv6')}</option>
              <option value="default">{t('preference.default')}</option>
            </select>
          </Field>
        ) : (
          <div className="settings-options">{renderCheckbox('prefer_ipv6')}</div>
        )}
        <div className="settings-options">
          {NODE_BOOLEAN_FLAGS.filter(
            key =>
              (supportsUplinkSelection || key !== 'bind_device') &&
              (mode !== 'member' || !NETWORK_TRANSPORT_FLAGS.has(key)) &&
              !RELAY_FLAGS.has(key) &&
              key !== 'enable_udp_fec' &&
              key !== 'enable_udp_fec_kcp' &&
              key !== 'enable_udp_fec_quic',
          ).map(key =>
            renderCheckbox(key, key === 'bind_device' || key === 'multi_thread' || key === 'enable_mss_clamp'),
          )}
        </div>
        {mode === 'instance' && (
          <>
            <div className="settings-options">
              <label className="check-row">
                <input
                  type="checkbox"
                  checked={value.enable_udp_fec === true}
                  disabled={busy}
                  onChange={event =>
                    onPatch(
                      event.target.checked
                        ? { enable_udp_fec: true }
                        : { enable_udp_fec: undefined, enable_udp_fec_kcp: undefined, enable_udp_fec_quic: undefined },
                    )
                  }
                />
                <span>{fieldLabel('enable_udp_fec')}</span>
              </label>
            </div>
            {value.enable_udp_fec === true && (
              <div className="settings-options fec-sub-options">
                {renderCheckbox('enable_udp_fec_kcp')}
                {renderCheckbox('enable_udp_fec_quic')}
              </div>
            )}
            <Field label={fieldLabel('data_compress_algo')} error={errorAt('data_compress_algo')}>
              <select
                aria-label={fieldLabel('data_compress_algo')}
                value={
                  value.data_compress_algo === 2 || value.data_compress_algo === 3 || value.data_compress_algo === 4
                    ? formatText(value.data_compress_algo)
                    : 'off'
                }
                disabled={busy}
                onChange={event =>
                  onPatch({
                    data_compress_algo: event.target.value === 'off' ? undefined : Number(event.target.value),
                  })
                }
              >
                <option value="off">{t('compression.disabled')}</option>
                <option value="2">{t('compression.zstd')}</option>
                <option value="4">LZ4</option>
                <option value="3">LZO</option>
              </select>
            </Field>
          </>
        )}
        {mode === 'instance' && (
          <div className="form-grid">
            {renderEnumField('encryption_algorithm', ENCRYPTION_ALGORITHMS)}
            {renderEnumField('default_protocol', NODE_PROTOCOLS)}
            {renderTextField('tld_dns_zone')}
          </div>
        )}
      </fieldset>

      <fieldset className="node-parameter-section form-stack" disabled={busy}>
        <legend>{t('sections.interface')}</legend>
        {supportsUplinkSelection && (
          <Field label={fieldLabel('uplink_mode')} error={errorAt('uplink') ?? errorAt('uplink.mode')}>
            <select
              aria-label={fieldLabel('uplink_mode')}
              value={uplinkMode}
              onChange={event =>
                onPatch({
                  uplink:
                    event.target.value === 'manual'
                      ? { mode: 'manual', interfaces: [] }
                      : { mode: 'auto', interfaces: [] },
                })
              }
            >
              <option value="auto">{t('uplink.auto')}</option>
              <option value="manual">{t('uplink.manual')}</option>
            </select>
          </Field>
        )}
        {supportsUplinkSelection && uplinkMode === 'manual' && (
          <UplinkInterfaces
            value={
              Array.isArray(uplink?.interfaces)
                ? uplink.interfaces.filter((name): name is string => typeof name === 'string')
                : []
            }
            onChange={interfaces => onPatch({ uplink: { mode: 'manual', interfaces } })}
            load={loadUplinkInventory}
            busy={busy}
            error={errorAt('uplink.interfaces')}
          />
        )}
        <div className="form-grid">
          {renderTextField('dev_name')}
          {renderTextField('mtu', true)}
          {renderTextField('instance_name')}
          {renderTextField('virtual_ipv6')}
          {mode === 'instance' && renderTextField('dhcp_ipv4_cidr')}
          {mode === 'instance' && renderTextField('dhcp_ipv6_cidr')}
          {supportsUplinkSelection && renderTextField('socket_mark', true)}
          {supportsUplinkSelection && renderTextField('netns')}
        </div>
        <div className="settings-options">{renderCheckbox('ipv6_public_addr_provider')}</div>
        {value.ipv6_public_addr_provider === true && renderTextField('ipv6_public_addr_prefix')}
        {renderRateField('instance_recv_bps_limit')}
      </fieldset>

      <fieldset className="node-parameter-section form-stack" disabled={busy}>
        <legend>{t('sections.addressing')}</legend>
        {renderListField('proxy_cidrs')}
        {renderListField('exit_nodes')}
        <div className="settings-options">{renderCheckbox('enable_relay_network_whitelist')}</div>
        {value.enable_relay_network_whitelist === true && renderListField('relay_network_whitelist')}
        <div className="settings-options">{renderCheckbox('enable_manual_routes')}</div>
        {value.enable_manual_routes === true && renderListField('routes')}
        <Field label={fieldLabel('socks5_mode')}>
          <select
            aria-label={fieldLabel('socks5_mode')}
            value={socksMode}
            onChange={event => {
              const next = event.target.value;
              onPatch({
                socks5_proxy:
                  next === 'port'
                    ? undefined
                    : next === 'disabled'
                      ? ''
                      : typeof value.socks5_proxy === 'string' && value.socks5_proxy
                        ? value.socks5_proxy
                        : `socks5://0.0.0.0:${typeof value.socks5_port === 'number' ? value.socks5_port : 1080}`,
              });
            }}
          >
            <option value="port">{t('socks.port')}</option>
            <option value="disabled">{t('lists.disabled')}</option>
            <option value="custom">{t('socks.custom')}</option>
          </select>
        </Field>
        {socksMode === 'port' && (
          <>
            <div className="settings-options">{renderCheckbox('enable_socks5')}</div>
            {value.enable_socks5 === true && renderTextField('socks5_port', true)}
          </>
        )}
        {socksMode === 'custom' && renderTextField('socks5_proxy')}
      </fieldset>

      <fieldset className="node-parameter-section form-stack" disabled={busy}>
        <legend>{t('sections.relay')}</legend>
        <div className="settings-options">{[...RELAY_FLAGS].map(key => renderCheckbox(key))}</div>
        {renderRateField('foreign_relay_bps_limit')}
      </fieldset>

      <DnsParameters value={value.dns} onChange={dns => onPatch({ dns })} busy={busy} />

      <fieldset className="node-parameter-section form-stack" disabled={busy}>
        <legend>{t('sections.discovery')}</legend>
        {['stun_servers', 'tcp_stun_servers', 'stun_servers_v6'].map(renderOptionalList)}
      </fieldset>

      <fieldset className="node-parameter-section form-stack" disabled={busy}>
        <legend>{t('sections.ports')}</legend>
        {['tcp_whitelist', 'udp_whitelist'].map(renderOptionalList)}
      </fieldset>

      <fieldset className="node-parameter-section form-stack" disabled={busy}>
        <legend>{t('sections.listeners')}</legend>
        {renderListField('listener_urls')}
        {renderListField('mapped_listeners')}
      </fieldset>

      <fieldset className="node-parameter-section form-stack" disabled={busy}>
        <legend>{t('sections.forwards')}</legend>
        {errorAt('port_forwards') && (
          <p role="alert" className="field-error">
            {errorAt('port_forwards')}
          </p>
        )}
        <div className="node-row-list">
          {forwards.map((item, index) => {
            const row = isConfigRecord(item) ? item : {};
            const path = `port_forwards.${index}`;
            const patchForward = (next: NodeConfigRecord) =>
              onPatch({ port_forwards: patchNodeRow(forwards, index, next) });
            return (
              <fieldset key={index} className="node-parameter-row form-stack">
                <legend>{t('rows.forward', { index: index + 1 })}</legend>
                {errorAt(path) && (
                  <p role="alert" className="field-error">
                    {errorAt(path)}
                  </p>
                )}
                <div className="form-grid">
                  <Field label={fieldLabel('proto')} error={errorAt(`${path}.proto`)}>
                    <select
                      aria-label={t('rows.field', { index: index + 1, field: fieldLabel('proto') })}
                      value={formatText(row.proto)}
                      onChange={event => patchForward({ proto: event.target.value })}
                    >
                      <option value="">—</option>
                      <option value="tcp">TCP</option>
                      <option value="udp">UDP</option>
                    </select>
                  </Field>
                  <Field label={fieldLabel('comment')}>
                    <TextDraft
                      label={fieldLabel('comment')}
                      value={formatText(row.comment)}
                      busy={busy}
                      onChange={comment => patchForward({ comment: comment || undefined })}
                    />
                  </Field>
                  {(['bind_ip', 'bind_port', 'dst_ip', 'dst_port'] as const).map(key => (
                    <Field key={key} label={fieldLabel(key)} error={errorAt(`${path}.${key}`)}>
                      <TextDraft
                        label={t('rows.field', { index: index + 1, field: fieldLabel(key) })}
                        value={formatText(row[key])}
                        numeric={key.endsWith('_port')}
                        busy={busy}
                        onChange={text =>
                          patchForward({ [key]: key.endsWith('_port') ? parseIntegerDraft(text) : text })
                        }
                      />
                    </Field>
                  ))}
                </div>
                <div className="actions">
                  <Button
                    type="button"
                    tone="danger"
                    icon="trash"
                    aria-label={t('actions.removeForward', { index: index + 1 })}
                    onClick={() => onPatch({ port_forwards: forwards.filter((_, rowIndex) => rowIndex !== index) })}
                  >
                    {t('actions.remove')}
                  </Button>
                </div>
              </fieldset>
            );
          })}
        </div>
        <div className="actions">
          <Button
            type="button"
            icon="plus"
            onClick={() =>
              onPatch({
                port_forwards: [
                  ...forwards,
                  { proto: 'tcp', bind_ip: '0.0.0.0', bind_port: 0, dst_ip: '', dst_port: 0 },
                ],
              })
            }
          >
            {t('actions.addForward')}
          </Button>
        </div>
      </fieldset>

      <fieldset className="node-parameter-section form-stack" disabled={busy}>
        <legend>{t('sections.portal')}</legend>
        {errorAt('vpn_portal_config') && (
          <p role="alert" className="field-error">
            {errorAt('vpn_portal_config')}
          </p>
        )}
        <label className="check-row">
          <input
            type="checkbox"
            checked={!!portal && portal.enabled !== false}
            onChange={event =>
              onPatch({
                vpn_portal_config: event.target.checked
                  ? buildEnabledPortal(portal)
                  : patchNodeRecord(portal, { enabled: false }),
              })
            }
          />
          <span>{fieldLabel('vpn_portal_enabled')}</span>
        </label>
        {errorAt('vpn_portal_config.enabled') && (
          <p role="alert" className="field-error">
            {errorAt('vpn_portal_config.enabled')}
          </p>
        )}
        {portal && (
          <>
            <Field label={fieldLabel('wireguard_listen')} error={errorAt('vpn_portal_config.wireguard_listen')}>
              <TextDraft
                label={fieldLabel('wireguard_listen')}
                value={formatText(portal.wireguard_listen)}
                busy={busy}
                onChange={text => patchPortal({ wireguard_listen: text })}
              />
            </Field>
            {errorAt('vpn_portal_config.clients') && (
              <p role="alert" className="field-error">
                {errorAt('vpn_portal_config.clients')}
              </p>
            )}
            <div className="node-row-list">
              {clients.map((item, index) => {
                const row = isConfigRecord(item) ? item : {};
                const path = `vpn_portal_config.clients.${index}`;
                return (
                  <fieldset key={index} className="node-parameter-row form-stack">
                    <legend>{t('rows.client', { index: index + 1 })}</legend>
                    {errorAt(path) && (
                      <p role="alert" className="field-error">
                        {errorAt(path)}
                      </p>
                    )}
                    <div className="form-grid">
                      {(['name', 'virtual_ip'] as const).map(key => (
                        <Field key={key} label={fieldLabel(`client_${key}`)} error={errorAt(`${path}.${key}`)}>
                          <TextDraft
                            label={t('rows.field', { index: index + 1, field: fieldLabel(`client_${key}`) })}
                            value={formatText(row[key])}
                            busy={busy}
                            onChange={text => patchClient(index, { [key]: text })}
                          />
                        </Field>
                      ))}
                    </div>
                    <Field label={fieldLabel('client_groups')} error={errorAt(`${path}.groups`)}>
                      <TextDraft
                        label={t('rows.field', { index: index + 1, field: fieldLabel('client_groups') })}
                        value={formatList(row.groups)}
                        multiline
                        busy={busy}
                        onChange={text => patchClient(index, { groups: nodeList(text) })}
                      />
                    </Field>
                    <div className="actions">
                      <Button
                        type="button"
                        tone="danger"
                        icon="trash"
                        aria-label={t('actions.removeClient', { index: index + 1 })}
                        onClick={() => patchPortal({ clients: clients.filter((_, rowIndex) => rowIndex !== index) })}
                      >
                        {t('actions.remove')}
                      </Button>
                    </div>
                  </fieldset>
                );
              })}
            </div>
            <div className="actions">
              <Button
                type="button"
                icon="plus"
                disabled={clients.length >= MAX_VPN_PORTAL_CLIENTS}
                onClick={() => patchPortal({ clients: [...clients, { name: '', virtual_ip: '', groups: [] }] })}
              >
                {t('actions.addClient')}
              </Button>
            </div>
          </>
        )}
      </fieldset>
    </div>
  );
}
