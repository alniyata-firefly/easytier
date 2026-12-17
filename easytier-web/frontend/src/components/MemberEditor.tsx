import { useCallback, useEffect, useRef, useState, type FormEvent } from 'react';
import { useTranslation } from 'react-i18next';
import { normalizeUplinkForTarget } from '../../../frontend-lib/src/modules/uplinkCapabilities';
import { UplinkInventoryError } from '../../../frontend-lib/src/modules/uplinkInventory';
import ApiClient, { type CentralNetworkDetail, type CentralNetworkMember } from '../lib/api';
import {
  applyNodePatch,
  NodeParameterValidationError,
  prepareNodeParametersForBackend,
  validateNodeParameters,
} from '../lib/node-config';
import { RuntimeDisplay } from '../lib/shared';
import { errorMessage, NetworkValidationError, splitList } from './NetworkSettingsForm';
import { NodeParameters } from './NodeParameters';
import { Alert, Button, Dialog, Field, Tabs, useNotice } from './ui';

type MemberConfig = Record<string, unknown> & {
  listener_urls?: string[];
  prefer_ipv6?: boolean;
  proxy_cidrs?: string[];
};

export const memberName = (member: CentralNetworkMember) =>
  member.hostname_override || member.alias || member.hostname || member.device_id;

export function MemberEditor({
  api,
  network,
  member,
  onClose,
  onSaved,
  supportsUplinkSelection = true,
}: {
  api: ApiClient;
  network: CentralNetworkDetail;
  member: CentralNetworkMember | null;
  onClose: () => void;
  onSaved: () => void;
  supportsUplinkSelection?: boolean;
}) {
  const { t } = useTranslation(['networks', 'node-config']);
  const [tab, setTab] = useState('basic');
  const [hostname, setHostname] = useState('');
  const [address, setAddress] = useState('');
  const [cidrs, setCidrs] = useState('');
  const [basicDirty, setBasicDirty] = useState(false);
  const [advancedDirty, setAdvancedDirty] = useState(false);
  const [config, setConfig] = useState<MemberConfig>();
  const [parametersValid, setParametersValid] = useState(true);
  const [rawJson, setRawJson] = useState('');
  const [loading, setLoading] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<unknown>(null);
  const [resetConfirm, setResetConfirm] = useState(false);
  const [loadAttempt, setLoadAttempt] = useState(0);
  const uplinkCapabilityRef = useRef(supportsUplinkSelection);
  uplinkCapabilityRef.current = supportsUplinkSelection;
  const notice = useNotice();

  const loadUplinkInventory = useCallback(() => {
    if (!member) return Promise.reject(new UplinkInventoryError('offline'));
    return api.get_network_interfaces(member.device_id, network.network_id);
  }, [api, member?.device_id, network.network_id]);

  useEffect(() => {
    let active = true;
    setTab('basic');
    setError(null);
    setConfig(undefined);
    setResetConfirm(false);
    setParametersValid(true);
    setBasicDirty(false);
    setAdvancedDirty(false);
    if (!member) {
      setRawJson('');
      return;
    }
    setHostname(member.hostname_override ?? '');
    setAddress(member.virtual_ipv4 ?? '');
    setCidrs((member.proxy_cidrs ?? []).join('\n'));
    setLoading(true);
    api
      .get_member_config(network.network_id, member.device_id)
      .then(value => {
        if (!active) return;
        const normalized = normalizeUplinkForTarget(value, uplinkCapabilityRef.current);
        setConfig(normalized);
        setRawJson(JSON.stringify(normalized, null, 2));
      })
      .catch(failure => {
        if (active) setError(failure);
      })
      .finally(() => {
        if (active) setLoading(false);
      });
    return () => {
      active = false;
    };
  }, [api, network.network_id, member?.device_id, loadAttempt]);

  useEffect(() => {
    if (supportsUplinkSelection) return;
    setConfig(value => (value ? normalizeUplinkForTarget(value, false) : value));
    setRawJson(value => {
      try {
        const parsed = JSON.parse(value);
        return parsed && typeof parsed === 'object' && !Array.isArray(parsed)
          ? JSON.stringify(normalizeUplinkForTarget(parsed, false), null, 2)
          : value;
      } catch {
        return value;
      }
    });
  }, [supportsUplinkSelection]);

  const changeConfig = (patch: Record<string, unknown>) => {
    const next = normalizeUplinkForTarget(applyNodePatch(config ?? {}, patch), supportsUplinkSelection);
    setConfig(next);
    setRawJson(JSON.stringify(next, null, 2));
    setAdvancedDirty(true);
    if (Array.isArray(patch.proxy_cidrs)) setCidrs(patch.proxy_cidrs.join('\n'));
  };

  const changeTab = (next: string) => {
    if (tab === 'basic' && next !== 'basic' && basicDirty && config) {
      const synced = { ...config, proxy_cidrs: splitList(cidrs) };
      setConfig(synced);
      setRawJson(JSON.stringify(synced, null, 2));
    }
    if (tab === 'json' && next !== 'json') {
      try {
        const parsed = JSON.parse(rawJson);
        if (!parsed || typeof parsed !== 'object' || Array.isArray(parsed)) {
          throw new NetworkValidationError('member.errors.jsonObject');
        }
        const normalized = normalizeUplinkForTarget(parsed, supportsUplinkSelection);
        setConfig(normalized);
        setRawJson(JSON.stringify(normalized, null, 2));
        if (Array.isArray(normalized.proxy_cidrs)) setCidrs(normalized.proxy_cidrs.join('\n'));
        setError(null);
      } catch (failure) {
        setError(failure);
        return;
      }
    }
    setTab(next);
  };

  const handleSubmit = async (event: FormEvent) => {
    event.preventDefault();
    if (!member || busy) return;
    setError(null);
    try {
      setBusy(true);
      const saveBasic = tab === 'basic' || basicDirty;
      const saveAdvanced = tab !== 'basic' || advancedDirty;
      const parseProxyCidrs = () =>
        splitList(cidrs).map(value => {
          if (value.includes(':')) throw new NetworkValidationError('member.errors.ipv4Only');
          const parts = value.split('->');
          if (parts.length > 2) throw new NetworkValidationError('member.errors.invalidCidr', { value });
          return parts
            .map(part => {
              const normalized = RuntimeDisplay.networkCidr(part);
              if (!normalized) throw new NetworkValidationError('member.errors.invalidCidr', { value });
              return normalized;
            })
            .join('->');
        });
      const normalizedProxyCidrs = saveBasic ? [...new Set(parseProxyCidrs())] : undefined;

      if (saveAdvanced && config) {
        const draft: MemberConfig = tab === 'json' ? JSON.parse(rawJson) : { ...config };
        if (!draft || typeof draft !== 'object' || Array.isArray(draft)) {
          throw new NetworkValidationError('member.errors.jsonObject');
        }
        if (normalizedProxyCidrs && tab === 'basic') draft.proxy_cidrs = normalizedProxyCidrs;
        const next = normalizeUplinkForTarget(draft, supportsUplinkSelection);
        const issues = validateNodeParameters(next);
        if (issues.length) throw new NodeParameterValidationError(issues[0]);
        await api.set_member_config(network.network_id, member.device_id, prepareNodeParametersForBackend(next));
      }

      if (saveBasic) {
        await api.update_network_member(network.network_id, member.device_id, {
          hostname_override: hostname.trim(),
          virtual_ipv4: address.trim(),
          proxy_cidrs: normalizedProxyCidrs ?? [],
        });
      }

      notice({ key: 'member.saved', ns: 'networks' }, 'success');
      onSaved();
      onClose();
    } catch (failure) {
      setError(failure);
    } finally {
      setBusy(false);
    }
  };

  const handleReset = async () => {
    if (!member) return;
    setBusy(true);
    setError(null);
    try {
      await api.clear_member_config(network.network_id, member.device_id);
      notice({ key: 'member.resetSaved', ns: 'networks' }, 'success');
      onSaved();
      onClose();
    } catch (failure) {
      setError(failure);
    } finally {
      setBusy(false);
    }
  };

  return (
    <Dialog
      open={!!member}
      title={t('member.title', { name: member ? memberName(member) : '' })}
      onClose={() => {
        if (!busy) onClose();
      }}
      wide
    >
      <Tabs
        items={[
          { id: 'basic', label: t('member.tabs.basic') },
          { id: 'advanced', label: t('member.tabs.advanced') },
          { id: 'json', label: t('member.tabs.json') },
        ]}
        value={tab}
        onChange={changeTab}
      />
      {error !== null && (
        <Alert tone="error">
          {error instanceof NodeParameterValidationError
            ? t(error.issue.key, { ns: 'node-config', ...error.issue.values })
            : errorMessage(error)}
          {!config && !loading && tab !== 'basic' && (
            <Button tone="ghost" onClick={() => setLoadAttempt(value => value + 1)}>
              {t('member.reloadConfig')}
            </Button>
          )}
        </Alert>
      )}
      <form className="form-stack" onSubmit={handleSubmit}>
        {tab === 'basic' ? (
          <>
            <Field label={t('member.hostname')}>
              <input
                aria-label={t('member.hostname')}
                value={hostname}
                onChange={event => {
                  setHostname(event.target.value);
                  setBasicDirty(true);
                }}
                disabled={busy}
              />
            </Field>
            <Field label={t('member.address')}>
              <input
                aria-label={t('member.address')}
                className="mono"
                value={address}
                onChange={event => {
                  setAddress(event.target.value);
                  setBasicDirty(true);
                }}
                disabled={busy}
              />
            </Field>
            <Field label={t('member.proxyCidrs')}>
              <textarea
                aria-label={t('member.proxyCidrs')}
                className="mono"
                rows={3}
                value={cidrs}
                onChange={event => {
                  setCidrs(event.target.value);
                  setBasicDirty(true);
                }}
                disabled={busy}
              />
            </Field>
          </>
        ) : loading ? (
          <p role="status" className="loading-lines">
            {t('member.loading')}
          </p>
        ) : !config ? (
          <Button tone="ghost" onClick={() => setLoadAttempt(value => value + 1)}>
            {t('actions.reload')}
          </Button>
        ) : tab === 'json' ? (
          <Field label={t('member.json')}>
            <textarea
              aria-label={t('member.json')}
              className="mono code-editor"
              rows={16}
              value={rawJson}
              onChange={event => {
                setRawJson(event.target.value);
                setAdvancedDirty(true);
              }}
              spellCheck={false}
              disabled={busy}
            />
          </Field>
        ) : (
          <NodeParameters
            loadUplinkInventory={loadUplinkInventory}
            supportsUplinkSelection={supportsUplinkSelection}
            mode="member"
            value={config}
            onPatch={changeConfig}
            busy={busy}
            onValidityChange={setParametersValid}
          />
        )}
        <div className="form-actions">
          <Button tone="ghost" type="button" onClick={onClose} disabled={busy}>
            {t('actions.cancel')}
          </Button>
          <Button
            type="submit"
            busy={busy}
            disabled={tab !== 'basic' && (loading || !config || (tab === 'advanced' && !parametersValid))}
          >
            {t('member.save')}
          </Button>
        </div>
      </form>
      {member?.has_override && (
        <div className="danger-actions">
          {resetConfirm ? (
            <>
              <p>{t('member.resetExplanation')}</p>
              <Button tone="ghost" onClick={() => setResetConfirm(false)} disabled={busy}>
                {t('member.cancelReset')}
              </Button>
              <Button tone="danger" busy={busy} onClick={handleReset}>
                {t('member.confirmReset')}
              </Button>
            </>
          ) : (
            <Button tone="ghost" onClick={() => setResetConfirm(true)} disabled={busy}>
              {t('member.reset')}
            </Button>
          )}
        </div>
      )}
    </Dialog>
  );
}
