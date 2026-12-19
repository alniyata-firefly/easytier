import { useEffect, useMemo, useRef, useState, type FormEvent } from 'react';
import { useTranslation } from 'react-i18next';
import { CustomLifetimeFields } from '../components/CustomLifetimeFields';
import { Alert, Button, Dialog, Empty, Field, Panel, Status, useNotice } from '../components/ui';
import type ApiClient from '../lib/api';
import type { ConsoleInfo, DeviceAccessToken, ManagementChannelStatus } from '../lib/api';
import { getApiBase } from '../lib/api-host';
import { errorDescriptor, useResource, type ErrorDescriptor } from '../lib/hooks';
import { currentLocale, formatDate } from '../lib/i18n';
import { MAX_MANAGEMENT_TOKEN_SECONDS, resolveLifetime } from '../lib/lifetime';
import { RuntimeDisplay } from '../lib/shared';

function buildConnectionCommand(info: ConsoleInfo, token: string) {
  const apiHost = new URL(getApiBase() || '.', window.location.href);
  const rawHost = info.config_server_host?.trim() || apiHost.hostname;
  const host = rawHost.includes(':') && !rawHost.startsWith('[') ? `[${rawHost}]` : rawHost;
  const configured = info.advertised_config_server_urls?.filter(Boolean) ?? [];
  const rawUrls = configured.length
    ? configured
    : info.advertised_config_server_url
      ? [info.advertised_config_server_url]
      : (info.config_server_protocols?.length ? info.config_server_protocols : [info.config_server_protocol]).map(
          protocol => `${protocol}://${host}:${info.config_server_port}/`,
        );
  const normalized = Array.from(new Set(rawUrls.map(raw => new URL(raw).href.replace(/\/$/, ''))));
  const address = normalized.join('\n');
  const publicKey = info.config_server_public_key?.trim() || '';
  const pubkeyArg = publicKey ? ` --config-server-pubkey ${RuntimeDisplay.shellQuote(publicKey)}` : '';

  if (normalized.length <= 1) {
    const endpoint = new URL(normalized[0] || `${info.config_server_protocol}://${host}:${info.config_server_port}/`);
    endpoint.pathname = `${endpoint.pathname.replace(/\/+$/, '')}/${encodeURIComponent(token)}`;
    return {
      address,
      publicKey,
      command: `easytier-core --config-server ${RuntimeDisplay.shellQuote(endpoint.href)}${pubkeyArg}`,
    };
  }

  return {
    address,
    publicKey,
    command: `easytier-core --config-server ${RuntimeDisplay.shellQuote(normalized.join(','))} --config-server-token ${RuntimeDisplay.shellQuote(token)}${pubkeyArg}`,
  };
}

const splitUrlLines = (text: string) =>
  Array.from(
    new Set(
      text
        .split(/[\s,]+/)
        .map(value => value.trim())
        .filter(Boolean),
    ),
  );

function ManagementChannelPanel({
  api,
  onUpdated,
}: {
  api: ApiClient;
  onUpdated?: () => void;
}) {
  const { t } = useTranslation('tokens');
  const notice = useNotice();
  const [status, setStatus] = useState<ManagementChannelStatus>();
  const [listenersText, setListenersText] = useState('');
  const [advertisedText, setAdvertisedText] = useState('');
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<ErrorDescriptor | { ns: 'tokens'; key: string; values?: Record<string, unknown> }>();

  useEffect(() => {
    let active = true;
    api
      .get_management_channel()
      .then(data => {
        if (!active) return;
        setStatus(data);
        setListenersText(data.listeners.join('\n'));
        setAdvertisedText(data.advertised_urls.join('\n'));
      })
      .catch(err => {
        if (!active) return;
        const code = err?.response?.status;
        if (code !== 403 && code !== 404) {
          setError(errorDescriptor(err));
        }
      });
    return () => {
      active = false;
    };
  }, [api]);

  if (!status && !error) return null;

  const syncFromStatus = (next: ManagementChannelStatus) => {
    setStatus(next);
    setListenersText(next.listeners.join('\n'));
    setAdvertisedText(next.advertised_urls.join('\n'));
    onUpdated?.();
  };

  const handleSave = async (event: FormEvent) => {
    event.preventDefault();
    if (busy) return;
    setError(undefined);
    const listeners = splitUrlLines(listenersText);
    const advertised_urls = splitUrlLines(advertisedText);
    if (listeners.length === 0) {
      setError({ ns: 'tokens', key: 'channel.listenerRequired' });
      return;
    }
    setBusy(true);
    try {
      const next = await api.update_management_channel({ listeners, advertised_urls });
      syncFromStatus(next);
      notice({ ns: 'tokens', key: 'channel.saved' });
    } catch (err) {
      setError(errorDescriptor(err));
    } finally {
      setBusy(false);
    }
  };

  const handleReset = async () => {
    if (busy) return;
    setError(undefined);
    setBusy(true);
    try {
      const next = await api.reset_management_channel();
      syncFromStatus(next);
      notice({ ns: 'tokens', key: 'channel.resetDone' });
    } catch (err) {
      setError(errorDescriptor(err));
    } finally {
      setBusy(false);
    }
  };

  return (
    <Panel title={t('channel.title')}>
      <form className="form-stack" onSubmit={handleSave}>
        {error ? <Alert tone="error">{t(error.key, { ns: error.ns, ...error.values })}</Alert> : null}
        <div className="form-grid">
          <Field label={t('channel.listeners')}>
            <textarea
              aria-label={t('channel.listeners')}
              rows={4}
              value={listenersText}
              onChange={event => setListenersText(event.target.value)}
              placeholder="udp://[::]:22020&#10;udp://0.0.0.0:22020&#10;tcp://[::]:22020&#10;tcp://0.0.0.0:22020"
              className="mono"
              disabled={busy}
            />
          </Field>
          <Field label={t('channel.advertisedUrls')}>
            <textarea
              aria-label={t('channel.advertisedUrls')}
              rows={4}
              value={advertisedText}
              onChange={event => setAdvertisedText(event.target.value)}
              placeholder="udp://example.com:22020&#10;tcp://example.com:22020"
              className="mono"
              disabled={busy}
            />
          </Field>
        </div>
        <div className="form-actions">
          {status?.customized ? (
            <Button tone="ghost" type="button" disabled={busy} onClick={handleReset}>
              {t('channel.reset')}
            </Button>
          ) : null}
          <Button type="submit" busy={busy}>
            {t('channel.save')}
          </Button>
        </div>
      </form>
    </Panel>
  );
}

export function TokensPage({
  api,
  consoleInfo,
  onConsoleInfoUpdated,
}: {
  api: ApiClient;
  consoleInfo: ConsoleInfo;
  onConsoleInfoUpdated?: () => void;
}) {
  const { t } = useTranslation('tokens');
  const [search, setSearch] = useState(
    () => new URLSearchParams(window.location.hash.split('?')[1] ?? '').get('q') ?? '',
  );
  const tokens = useResource(() => api.list_device_access_tokens(), 'device-access-tokens', 15000);
  const notice = useNotice();
  const [issuing, setIssuing] = useState(false);
  const [label, setLabel] = useState('');
  const [machineId, setMachineId] = useState('');
  const [lifetime, setLifetime] = useState('');
  const [customLifetime, setCustomLifetime] = useState('7');
  const [busy, setBusy] = useState(false);
  const [failure, setFailure] = useState<ErrorDescriptor>();
  const [target, setTarget] = useState<DeviceAccessToken>();
  const [operation, setOperation] = useState<'rotate' | 'delete'>('delete');
  const [secret, setSecret] = useState<{ token: string; label: string }>();
  const [showToken, setShowToken] = useState(false);
  const channelRef = useRef<BroadcastChannel | undefined>(undefined);

  const error = failure ? t(failure.key, { ns: failure.ns, ...failure.values }) : '';

  useEffect(() => {
    if (!('BroadcastChannel' in window)) return;
    const channel = new BroadcastChannel('easytier-device-access-tokens');
    channelRef.current = channel;
    channel.onmessage = () => {
      api.clear_snapshots();
      tokens.refresh();
      setSecret(undefined);
    };
    return () => {
      channel.close();
      channelRef.current = undefined;
    };
  }, [api]);

  const notifyChanged = () => {
    tokens.refresh();
    channelRef.current?.postMessage({ type: 'changed' });
  };

  const handleIssue = async (event: FormEvent) => {
    event.preventDefault();
    if (busy) return;
    setFailure(undefined);
    const expiry = resolveLifetime(lifetime, customLifetime, MAX_MANAGEMENT_TOKEN_SECONDS, true);
    if (!expiry.valid) {
      setFailure({
        ns: 'common',
        key: 'errors.duration',
        values: { maxDays: MAX_MANAGEMENT_TOKEN_SECONDS / 86400 },
      });
      return;
    }
    setBusy(true);
    try {
      const result = await api.create_device_access_token({
        label: label.trim(),
        ...(machineId.trim() ? { machine_id: machineId.trim() } : {}),
        ...(expiry.seconds === undefined ? {} : { expires_in_seconds: expiry.seconds }),
      });
      setIssuing(false);
      setSecret({ token: result.token, label: result.info.label });
      setShowToken(false);
      setLabel('');
      setMachineId('');
      notifyChanged();
      notice({ ns: 'tokens', key: 'notice.issued' });
    } catch (err) {
      setFailure(errorDescriptor(err));
    } finally {
      setBusy(false);
    }
  };

  const handleAction = async () => {
    if (!target || busy) return;
    setBusy(true);
    setFailure(undefined);
    try {
      if (operation === 'rotate') {
        const result = await api.rotate_device_access_token(target.id);
        setSecret({ token: result.token, label: result.info.label });
        setShowToken(false);
      } else {
        await api.revoke_device_access_token(target.id);
        setSecret(undefined);
      }
      setTarget(undefined);
      notifyChanged();
      notice({ ns: 'tokens', key: operation === 'rotate' ? 'notice.rotated' : 'notice.deleted' });
    } catch (err) {
      setFailure(errorDescriptor(err));
    } finally {
      setBusy(false);
    }
  };

  const copyValue = async (value: string) =>
    notice({ ns: 'tokens', key: (await RuntimeDisplay.copyText(value)) ? 'notice.copied' : 'notice.copyFailed' }, 'info');

  const connectionInfo = secret ? buildConnectionCommand(consoleInfo, secret.token) : undefined;
  const rows = useMemo(
    () =>
      (tokens.data ?? []).filter(token =>
        `${token.label} ${token.machine_id ?? ''} ${token.id}`
          .toLocaleLowerCase()
          .includes(search.trim().toLocaleLowerCase()),
      ),
    [tokens.data, search],
  );

  if (consoleInfo.webhook_auth) {
    return <Empty title={t('app:scope.external')} />;
  }

  return (
    <div className="page stack">
      {tokens.error ? <Alert tone="error">{tokens.error}</Alert> : null}
      {consoleInfo.server_logs_access ? (
        <ManagementChannelPanel api={api} onUpdated={onConsoleInfoUpdated} />
      ) : null}
      <Panel
        className="list-panel"
        title={t('page.credentials')}
        action={
          <div className="list-header-actions">
            <input
              type="search"
              className="search-input"
              aria-label={t('page.search')}
              placeholder={t('page.search')}
              value={search}
              onChange={event => setSearch(event.target.value)}
            />
            <Button
              icon="refresh"
              tone="ghost"
              disabled={tokens.loading}
              onClick={() => {
                api.clear_snapshots();
                tokens.refresh();
              }}
            >
              {t('actions.refresh')}
            </Button>
            <Button
              icon="plus"
              onClick={() => {
                setIssuing(true);
                setFailure(undefined);
                setSecret(undefined);
              }}
            >
              {t('actions.issue')}
            </Button>
          </div>
        }
      >
        {tokens.data === undefined && tokens.loading ? (
          <div className="loading">{t('page.loading')}</div>
        ) : rows.length ? (
          <div className="table-wrap">
            <table className="data-table">
              <thead>
                <tr>
                  <th>{t('page.name')}</th>
                  <th>{t('page.status')}</th>
                  <th>{t('page.deviceId')}</th>
                  <th>{t('page.lastUsed')}</th>
                  <th>{t('page.expires')}</th>
                  <th>{t('page.actions')}</th>
                </tr>
              </thead>
              <tbody>
                {rows.map(token => (
                  <tr key={token.id}>
                    <td>
                      <span className="entity-name">{token.label}</span>
                    </td>
                    <td>
                      <Status
                        state={
                          token.expires_at && Date.parse(token.expires_at) < Date.now()
                            ? 'expired'
                            : token.machine_id
                              ? 'bound'
                              : 'unbound'
                        }
                      />
                    </td>
                    <td className="mono">{token.machine_id?.slice(0, 8) || '—'}</td>
                    <td>
                      {token.last_used_at
                        ? formatDate(token.last_used_at, { dateStyle: 'medium', timeStyle: 'medium' })
                        : '—'}
                    </td>
                    <td>
                      {token.expires_at ? formatDate(token.expires_at, { dateStyle: 'medium' }) : t('page.noExpiry')}
                    </td>
                    <td>
                      <div className="actions">
                        <Button
                          tone="ghost"
                          onClick={() => {
                            setOperation('rotate');
                            setTarget(token);
                            setFailure(undefined);
                            setSecret(undefined);
                          }}
                        >
                          {t('actions.rotate')}
                        </Button>
                        <Button
                          tone="danger"
                          onClick={() => {
                            setOperation('delete');
                            setTarget(token);
                            setFailure(undefined);
                            setSecret(undefined);
                          }}
                        >
                          {t('actions.delete')}
                        </Button>
                      </div>
                    </td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        ) : (
          <Empty
            title={t(search ? 'page.noMatches' : 'page.none')}
            action={
              search ? (
                <Button tone="ghost" onClick={() => setSearch('')}>
                  {t('page.clearSearch')}
                </Button>
              ) : (
                <Button
                  onClick={() => {
                    setIssuing(true);
                    setFailure(undefined);
                  }}
                >
                  {t('actions.issue')}
                </Button>
              )
            }
          />
        )}
      </Panel>

      <Dialog
        open={issuing}
        title={t('issue.title')}
        onClose={() => {
          if (!busy) {
            setIssuing(false);
            setFailure(undefined);
          }
        }}
      >
        <form className="form-stack" onSubmit={handleIssue}>
          {error ? <Alert tone="error">{error}</Alert> : null}
          <Field label={t('page.name')}>
            <input
              value={label}
              required
              maxLength={128}
              onChange={event => setLabel(event.target.value)}
              disabled={busy}
            />
          </Field>
          <Field label={t('issue.machine')}>
            <input
              value={machineId}
              onChange={event => setMachineId(event.target.value)}
              disabled={busy}
              pattern="[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}"
            />
          </Field>
          <Field label={t('issue.lifetime')}>
            <select
              aria-label={t('issue.lifetime')}
              value={lifetime}
              onChange={event => setLifetime(event.target.value)}
              disabled={busy}
            >
              <option value="">{t('page.noExpiry')}</option>
              {[7, 30, 90, 365].map(days => (
                <option key={days} value={String(days * 86400)}>
                  {t('issue.days', { count: days, countFormatted: days.toLocaleString(currentLocale()) })}
                </option>
              ))}
              <option value="custom">{t('common:duration.custom')}</option>
            </select>
          </Field>
          {lifetime === 'custom' && (
            <CustomLifetimeFields
              value={customLifetime}
              maxDays={MAX_MANAGEMENT_TOKEN_SECONDS / 86400}
              disabled={busy}
              onValueChange={setCustomLifetime}
            />
          )}
          <div className="actions end">
            <Button tone="ghost" disabled={busy} onClick={() => setIssuing(false)}>
              {t('actions.cancel')}
            </Button>
            <Button type="submit" busy={busy}>
              {t('actions.issue')}
            </Button>
          </div>
        </form>
      </Dialog>

      <Dialog
        open={!!target}
        title={operation === 'rotate' ? t('rotate.title') : t('delete.title')}
        onClose={() => {
          if (!busy) setTarget(undefined);
        }}
      >
        {error ? <Alert tone="error">{error}</Alert> : null}
        <p>{operation === 'rotate' ? t('rotate.hint', { name: target?.label }) : t('delete.hint', { name: target?.label })}</p>
        <div className="actions end">
          <Button tone="ghost" disabled={busy} onClick={() => setTarget(undefined)}>
            {t('actions.cancel')}
          </Button>
          <Button tone={operation === 'delete' ? 'danger' : 'primary'} busy={busy} onClick={handleAction}>
            {operation === 'rotate' ? t('actions.rotateToken') : t('actions.deleteToken')}
          </Button>
        </div>
      </Dialog>

      <Dialog
        open={!!secret}
        title={t('connection.title')}
        onClose={() => {
          setSecret(undefined);
          setShowToken(false);
        }}
      >
        {secret && connectionInfo ? (
          <>
            <Alert>{t('connection.once')}</Alert>
            <Field label={t('connection.address')}>
              <div className="secret-box mono">{connectionInfo.address}</div>
            </Field>
            <Button icon="copy" tone="ghost" onClick={() => copyValue(connectionInfo.address)}>
              {t('actions.copyAddress')}
            </Button>
            {connectionInfo.publicKey ? (
              <>
                <Field label={t('connection.publicKey')}>
                  <div className="secret-box mono">{connectionInfo.publicKey}</div>
                </Field>
                <Button icon="copy" tone="ghost" onClick={() => copyValue(connectionInfo.publicKey)}>
                  {t('actions.copyPublicKey')}
                </Button>
              </>
            ) : null}
            <Field label={t('connection.token')}>
              <div className="secret-box mono">{showToken ? secret.token : '•'.repeat(32)}</div>
            </Field>
            <div className="actions">
              <Button icon="copy" onClick={() => copyValue(secret.token)}>
                {t('actions.copyToken')}
              </Button>
              <Button icon="eye" tone="ghost" onClick={() => setShowToken(!showToken)}>
                {showToken ? t('actions.hide') : t('actions.show')}
              </Button>
            </div>
            <details>
              <summary>{t('connection.commandLine')}</summary>
              <div className="secret-box mono" style={{ marginTop: 12 }}>
                {connectionInfo.command}
              </div>
              <Button
                icon="copy"
                tone="ghost"
                onClick={() => copyValue(connectionInfo.command)}
                style={{ marginTop: 12 }}
              >
                {t('actions.copyCommand')}
              </Button>
            </details>
          </>
        ) : null}
      </Dialog>
    </div>
  );
}
