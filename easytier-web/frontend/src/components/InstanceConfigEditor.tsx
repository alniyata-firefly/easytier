import { useCallback, useEffect, useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import type { RemoteClient } from '../../../frontend-lib/src/modules/api';
import { normalizeUplinkForTarget } from '../../../frontend-lib/src/modules/uplinkCapabilities';
import { UplinkInventoryError } from '../../../frontend-lib/src/modules/uplinkInventory';
import { errorDescriptor } from '../lib/hooks';
import {
  applyNodePatch,
  NodeParameterValidationError,
  prepareNodeParametersForBackend,
  validateNodeParameters,
} from '../lib/node-config';
import { NetworkTypes } from '../lib/shared';
import { InstanceAclEditor, validateInstanceAcl } from './InstanceAclEditor';
import { NodeParameters } from './NodeParameters';
import { Alert, Button, Field, Tabs } from './ui';

type Config = NetworkTypes.NetworkConfig;
type SaveMode = 'save' | 'run';
type IdentityMode = 'secret' | 'credential';
type UiError = { key: string; ns: string; values?: Record<string, unknown> };

class InstanceConfigError extends Error {}

const parsePeerUrls = (text: string) =>
  text
    .split('\n')
    .map(row => row.trim())
    .filter(Boolean);

const normalizeConfigForTarget = (config: Config, supported: boolean): Config =>
  normalizeUplinkForTarget(config as unknown as Record<string, unknown>, supported) as unknown as Config;

const buildBackendDraft = (config: Config, supported = true): Config =>
  prepareNodeParametersForBackend(
    normalizeConfigForTarget(config, supported) as unknown as Record<string, unknown>,
  ) as unknown as Config;

export function validateInstanceConfigDraft(config: Config, instanceId: string, identity?: IdentityMode): void {
  if (typeof config.instance_id !== 'string' || config.instance_id.toLowerCase() !== instanceId.toLowerCase()) {
    throw new InstanceConfigError('editor.wrongId');
  }
  if (identity === 'credential' && !(config.credential_secret ?? '').trim()) {
    throw new InstanceConfigError('editor.credentialRequired');
  }
  if (config.networking_method === NetworkTypes.NetworkingMethod.PublicServer && !(config.public_server_url ?? '').trim()) {
    throw new InstanceConfigError('editor.serverRequired');
  }
  const issues = validateNodeParameters(config as unknown as Record<string, unknown>);
  if (issues.length) throw new NodeParameterValidationError(issues[0]);
  const aclError = validateInstanceAcl(config.acl);
  if (aclError) throw new InstanceConfigError(aclError);
}

export function InstanceConfigEditor({
  remote,
  instanceId,
  isNew = false,
  online,
  checkPermission,
  onSaved,
  onBusyChange,
  supportsUplinkSelection = true,
}: {
  remote: RemoteClient;
  instanceId: string;
  isNew?: boolean;
  online: boolean;
  checkPermission: () => Promise<void>;
  onSaved: (mode: SaveMode) => void;
  onBusyChange: (value: boolean) => void;
  supportsUplinkSelection?: boolean;
}) {
  const { t } = useTranslation(['devices', 'node-config']);
  const [config, setConfig] = useState<Config>();
  const [text, setText] = useState('');
  const [busy, setBusy] = useState(false);
  const [loading, setLoading] = useState(true);
  const [peerText, setPeerText] = useState('');
  const [identity, setIdentity] = useState<IdentityMode>('secret');
  const [tab, setTab] = useState('basic');
  const [error, setError] = useState<UiError>();
  const [validated, setValidated] = useState(false);
  const [showSecret, setShowSecret] = useState(false);

  const uplinkCapabilityRef = useRef(supportsUplinkSelection);
  uplinkCapabilityRef.current = supportsUplinkSelection;
  const mountedRef = useRef(true);
  const lockedRef = useRef(false);

  const loadUplinkInventory = useCallback(() => {
    if (!online) return Promise.reject(new UplinkInventoryError('offline'));
    if (!remote.get_network_interfaces) return Promise.reject(new UplinkInventoryError('unsupported'));
    return remote.get_network_interfaces(instanceId);
  }, [remote, instanceId, online]);

  const shownError = error ? t(error.key, { ns: error.ns, ...error.values }) : '';

  const acceptConfig = (value: Config) => {
    const next = normalizeConfigForTarget(value, uplinkCapabilityRef.current);
    setConfig(next);
    setPeerText((next.peer_urls ?? []).join('\n'));
    setIdentity(next.credential_secret ? 'credential' : 'secret');
    setShowSecret(false);
  };

  useEffect(() => {
    mountedRef.current = true;
    let current = true;
    const load = async () => {
      try {
        const initial = isNew
          ? { ...NetworkTypes.DEFAULT_NETWORK_CONFIG(), instance_id: instanceId, listener_urls: [] }
          : await remote.get_network_config(instanceId);
        const generated = await remote.generate_config(buildBackendDraft(initial, uplinkCapabilityRef.current));
        if (!generated.toml_config || generated.error) throw new InstanceConfigError('editor.invalid');
        if (current) {
          acceptConfig(initial);
          setText(generated.toml_config);
        }
      } catch (failure) {
        if (current) {
          setError(
            failure instanceof InstanceConfigError ? { key: failure.message, ns: 'devices' } : errorDescriptor(failure),
          );
        }
      } finally {
        if (current) setLoading(false);
      }
    };
    void load();
    return () => {
      current = false;
      mountedRef.current = false;
    };
  }, [remote, instanceId, isNew]);

  useEffect(() => {
    if (supportsUplinkSelection) return;
    setConfig(value => (value ? normalizeConfigForTarget(value, false) : value));
    setValidated(false);
  }, [supportsUplinkSelection]);

  const handlePatch = (patch: Record<string, unknown>) => {
    setConfig(previous =>
      previous
        ? normalizeConfigForTarget(
            applyNodePatch(previous as unknown as Record<string, unknown>, patch) as unknown as Config,
            supportsUplinkSelection,
          )
        : previous,
    );
    setValidated(false);
  };

  const runExclusive = async (task: () => Promise<void>) => {
    if (lockedRef.current) return;
    lockedRef.current = true;
    setBusy(true);
    onBusyChange(true);
    setError(undefined);
    try {
      await task();
    } catch (failure) {
      if (mountedRef.current) {
        setError(
          failure instanceof NodeParameterValidationError
            ? { key: failure.issue.key, ns: 'node-config', values: failure.issue.values }
            : failure instanceof InstanceConfigError
              ? { key: failure.message, ns: 'devices' }
              : errorDescriptor(failure),
        );
      }
    } finally {
      lockedRef.current = false;
      onBusyChange(false);
      if (mountedRef.current) setBusy(false);
    }
  };

  const buildDraft = (): Config => {
    if (!config) throw new InstanceConfigError('editor.loadFailed');
    return normalizeConfigForTarget({ ...config, peer_urls: parsePeerUrls(peerText) }, uplinkCapabilityRef.current);
  };

  const generateToml = async (next: Config): Promise<string> => {
    const normalized = normalizeConfigForTarget(next, uplinkCapabilityRef.current);
    validateInstanceConfigDraft(normalized, instanceId, identity);
    const generated = await remote.generate_config(buildBackendDraft(normalized, uplinkCapabilityRef.current));
    if (!generated.toml_config || generated.error) throw new InstanceConfigError('editor.invalid');
    return generated.toml_config;
  };

  const parseToml = async (): Promise<Config> => {
    const parsed = await remote.parse_config(text);
    if (!parsed.config || parsed.error) throw new InstanceConfigError('editor.invalid');
    const normalized = normalizeConfigForTarget(parsed.config, uplinkCapabilityRef.current);
    validateInstanceConfigDraft(normalized, instanceId);
    return normalized;
  };

  const resolveCurrentConfig = async (): Promise<Config> => {
    if (tab === 'toml') return parseToml();
    const next = buildDraft();
    const generated = await generateToml(next);
    if (mountedRef.current) setText(generated);
    return next;
  };

  const switchTab = (next: string) =>
    runExclusive(async () => {
      if (next === tab) return;
      if (tab === 'toml') {
        const parsed = await parseToml();
        if (mountedRef.current) acceptConfig(parsed);
      } else if (next === 'toml') {
        const generated = await generateToml(buildDraft());
        if (mountedRef.current) setText(generated);
      }
      if (mountedRef.current) {
        setTab(next);
        setValidated(false);
      }
    });

  const handleValidate = () =>
    runExclusive(async () => {
      const next = await resolveCurrentConfig();
      if (online) await remote.validate_config(buildBackendDraft(next, uplinkCapabilityRef.current));
      if (mountedRef.current) {
        if (tab === 'toml') acceptConfig(next);
        setValidated(true);
      }
    });

  const handleSubmit = (mode: SaveMode) =>
    runExclusive(async () => {
      if (mode === 'run' && !online) throw new InstanceConfigError('editor.offline');
      const next = await resolveCurrentConfig();
      await checkPermission();
      if (online) await remote.validate_config(buildBackendDraft(next, uplinkCapabilityRef.current));
      if (mode === 'run') {
        await remote.run_network(buildBackendDraft(next, uplinkCapabilityRef.current), true);
      } else {
        await remote.save_config(buildBackendDraft(next, uplinkCapabilityRef.current));
      }
      if (mountedRef.current) onSaved(mode);
    });

  if (loading) {
    return (
      <p className="loading" role="status">
        {t('editor.loading')}
      </p>
    );
  }

  if (!config) {
    return <Alert tone="error">{shownError || t('editor.loadFailed')}</Alert>;
  }

  return (
    <div className="form-stack">
      {shownError && <Alert tone="error">{shownError}</Alert>}
      <div className="mono">{instanceId}</div>
      <Tabs
        items={['basic', 'advanced', 'acl', 'toml'].map(id => ({ id, label: t(`editor.sections.${id}`) }))}
        value={tab}
        onChange={next => {
          if (!busy) void switchTab(next);
        }}
      />
      {tab === 'basic' && (
        <>
          <div className="form-grid">
            <Field label={t('editor.networkName')}>
              <input
                value={config.network_name ?? ''}
                disabled={busy}
                onChange={event => handlePatch({ network_name: event.target.value })}
              />
            </Field>
            <Field label={t('labels.hostname')}>
              <input
                value={config.hostname ?? ''}
                disabled={busy}
                onChange={event => handlePatch({ hostname: event.target.value })}
              />
            </Field>
            <Field label={t('editor.identityMode')}>
              <select
                value={identity}
                disabled={busy}
                onChange={event => {
                  const next = event.target.value as IdentityMode;
                  setIdentity(next);
                  setShowSecret(false);
                  if (next === 'secret') {
                    handlePatch({ credential_secret: undefined });
                  } else {
                    handlePatch({ secure_mode: { ...config.secure_mode, enabled: true } });
                  }
                }}
              >
                <option value="secret">{t('editor.sharedSecret')}</option>
                <option value="credential">{t('editor.credential')}</option>
              </select>
            </Field>
            <Field label={t(identity === 'credential' ? 'editor.credential' : 'editor.networkSecret')}>
              <input
                type={showSecret ? 'text' : 'password'}
                autoComplete="new-password"
                value={identity === 'credential' ? (config.credential_secret ?? '') : (config.network_secret ?? '')}
                disabled={busy}
                onChange={event =>
                  handlePatch(
                    identity === 'credential'
                      ? { credential_secret: event.target.value }
                      : { network_secret: event.target.value },
                  )
                }
              />
            </Field>
            <Field label={t('labels.virtualIpv4')}>
              <input
                value={config.virtual_ipv4 ?? ''}
                disabled={busy || !!config.dhcp}
                onChange={event => handlePatch({ virtual_ipv4: event.target.value })}
              />
            </Field>
            <Field label={t('editor.ipv4Length')}>
              <input
                type="number"
                min={1}
                max={32}
                value={config.network_length ?? ''}
                disabled={busy || !!config.dhcp}
                onChange={event =>
                  handlePatch({ network_length: event.target.value === '' ? undefined : Number(event.target.value) })
                }
              />
            </Field>
            <Field label={t('editor.networkMethod')}>
              <select
                value={config.networking_method}
                disabled={busy}
                onChange={event => handlePatch({ networking_method: Number(event.target.value) })}
              >
                {[
                  NetworkTypes.NetworkingMethod.Manual,
                  NetworkTypes.NetworkingMethod.PublicServer,
                  NetworkTypes.NetworkingMethod.Standalone,
                ].map(method => (
                  <option key={method} value={method}>
                    {t(`editor.method.${method}`)}
                  </option>
                ))}
              </select>
            </Field>
            {config.networking_method === NetworkTypes.NetworkingMethod.Manual && (
              <Field label={t('editor.peers')}>
                <textarea
                  value={peerText}
                  disabled={busy}
                  onChange={event => {
                    setPeerText(event.target.value);
                    setValidated(false);
                  }}
                />
              </Field>
            )}
            {config.networking_method === NetworkTypes.NetworkingMethod.PublicServer && (
              <Field label={t('editor.publicServer')}>
                <input
                  value={config.public_server_url ?? ''}
                  disabled={busy}
                  onChange={event => handlePatch({ public_server_url: event.target.value })}
                />
              </Field>
            )}
          </div>
          <div className="actions">
            <label className="check-row">
              <input
                type="checkbox"
                checked={!!config.dhcp}
                disabled={busy}
                onChange={event => handlePatch({ dhcp: event.target.checked })}
              />
              {t('editor.dhcp')}
            </label>
            {identity === 'secret' && (
              <label className="check-row">
                <input
                  type="checkbox"
                  checked={config.secure_mode?.enabled === true}
                  disabled={busy}
                  onChange={event =>
                    handlePatch({
                      secure_mode: event.target.checked ? { ...config.secure_mode, enabled: true } : undefined,
                    })
                  }
                />
                {t('editor.secureMode')}
              </label>
            )}
            <Button tone="ghost" icon="eye" disabled={busy} onClick={() => setShowSecret(value => !value)}>
              {t(showSecret ? 'editor.hideSecret' : 'editor.showSecret')}
            </Button>
          </div>
        </>
      )}
      {tab === 'advanced' && (
        <NodeParameters
          loadUplinkInventory={loadUplinkInventory}
          supportsUplinkSelection={supportsUplinkSelection}
          mode="instance"
          value={config as unknown as Record<string, unknown>}
          onPatch={handlePatch}
          busy={busy}
        />
      )}
      {tab === 'acl' && (
        <InstanceAclEditor value={config.acl} onChange={acl => handlePatch({ acl })} busy={busy} />
      )}
      {tab === 'toml' && (
        <>
          <Alert tone="warning">{t('runtime.tomlWarning')}</Alert>
          <Field label={t('editor.toml')}>
            <textarea
              className="code-editor mono"
              rows={18}
              value={text}
              spellCheck={false}
              autoComplete="off"
              disabled={busy}
              onChange={event => {
                setText(event.target.value);
                setValidated(false);
              }}
            />
          </Field>
        </>
      )}
      {validated && (
        <Alert tone="success">{online ? t('editor.validated') : t('editor.parsedOffline')}</Alert>
      )}
      <div className="actions end">
        <Button tone="ghost" disabled={busy} onClick={handleValidate}>
          {t('editor.validate')}
        </Button>
        <Button disabled={busy} onClick={() => handleSubmit('save')}>
          {t('editor.save')}
        </Button>
        <Button icon="play" disabled={busy || !online} busy={busy} onClick={() => handleSubmit('run')}>
          {t('editor.saveRun')}
        </Button>
      </div>
    </div>
  );
}
