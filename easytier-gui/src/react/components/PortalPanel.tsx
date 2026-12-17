import { useEffect, useState } from 'react';
import { useTranslation } from 'react-i18next';
import QRCode from 'qrcode';
import { type GUIRemoteClient, copyText } from '../../native/bridge';
import type { NetworkTypes } from '../lib/shared';
import {
  normalizeVpnPortalEndpoint,
  validVpnPortalAddress,
  vpnPortalClientConfig,
  vpnPortalEndpoint,
  vpnPortalListener,
  vpnPortalUsedIps,
} from '../../../../easytier-web/frontend-lib/src/modules/vpnPortal';
import { Alert, Button, Dialog, Empty, Field, useNotice } from './ui';

const PORTAL_POLL_INTERVAL_MS = 5000;
const MAX_PORTAL_CLIENTS = 64;
const CLIENT_NAME_PATTERN = /^[a-zA-Z0-9](?:[a-zA-Z0-9-]{0,61}[a-zA-Z0-9])?$/;

export function PortalPanel({
  id,
  info,
  client,
  readOnly,
}: {
  id: string;
  info: NetworkTypes.NetworkInstanceRunningInfo;
  client: GUIRemoteClient;
  readOnly: boolean;
}) {
  const { t } = useTranslation('client');
  const notice = useNotice();
  const [portal, setPortal] = useState<NetworkTypes.VpnPortalInfo>();
  const [error, setError] = useState('');
  const [busy, setBusy] = useState(false);
  const [adding, setAdding] = useState(false);
  const [clientName, setClientName] = useState('');
  const [clientAddress, setClientAddress] = useState('');
  const [clientGroups, setClientGroups] = useState('');
  const [selectedClientName, setSelectedClientName] = useState('');
  const [customEndpoint, setCustomEndpoint] = useState('');
  const [qrDataUrl, setQrDataUrl] = useState('');
  const [removingTarget, setRemovingTarget] = useState<string>();

  const refreshPortalInfo = async () => {
    try {
      setPortal(await client.get_vpn_portal_info(id));
      setError('');
    } catch {
      setError(t('refreshError'));
    }
  };

  useEffect(() => {
    let alive = true;
    let timer: ReturnType<typeof setTimeout>;

    const poll = async () => {
      try {
        const next = await client.get_vpn_portal_info(id);
        if (alive) {
          setPortal(next);
          setError('');
        }
      } catch {
        if (alive) {
          setError(t('refreshError'));
        }
      }
      if (alive) {
        timer = setTimeout(poll, PORTAL_POLL_INTERVAL_MS);
      }
    };

    void poll();
    return () => {
      alive = false;
      clearTimeout(timer);
    };
  }, [id, client, t]);

  const clients = portal?.clients ?? [];
  const selectedClient = clients.find(item => item.name === selectedClientName);
  const automaticEndpoint = vpnPortalEndpoint(portal?.listener ?? '', info.my_node_info);
  const listenerPort = vpnPortalListener(portal?.listener ?? '')?.port ?? '';
  const resolvedEndpoint = normalizeVpnPortalEndpoint(
    customEndpoint || automaticEndpoint,
    listenerPort,
  );
  const clientConfig = vpnPortalClientConfig(
    selectedClient?.client_config ?? portal?.client_config ?? '',
    resolvedEndpoint,
  );

  useEffect(() => {
    let alive = true;
    setQrDataUrl('');
    if (clientConfig) {
      void QRCode.toDataURL(clientConfig, { width: 230, margin: 1 })
        .then(value => {
          if (alive) setQrDataUrl(value);
        })
        .catch(() => {});
    }
    return () => {
      alive = false;
    };
  }, [clientConfig]);

  const runMutation = async (operation: () => Promise<unknown>) => {
    setBusy(true);
    try {
      await operation();
      await refreshPortalInfo();
    } catch {
      setError(t('nativeError'));
    } finally {
      setBusy(false);
    }
  };

  const isNameValid =
    CLIENT_NAME_PATTERN.test(clientName) &&
    !clients.some(item => item.name === clientName);
  const usedIps = vpnPortalUsedIps(
    { instance_id: id, running: true, error_msg: '', detail: info },
    clients,
  );
  const [ipAddress, prefixText] = clientAddress.split('/');
  const isAddressValid = validVpnPortalAddress(
    ipAddress,
    prefixText ? Number(prefixText) : undefined,
    usedIps,
  );
  const canAddClient =
    isNameValid && isAddressValid && clients.length < MAX_PORTAL_CLIENTS;

  const openAddDialog = () => {
    setClientName(`device-${crypto.randomUUID().slice(0, 8)}`);
    setClientAddress('');
    setClientGroups('');
    setAdding(true);
  };

  const handleAddClient = () => {
    void runMutation(async () => {
      const parsedGroups = clientGroups
        .split(/[\n,]/)
        .map(item => item.trim())
        .filter(Boolean);
      await client.add_vpn_portal_client(id, {
        name: clientName,
        virtual_ip: clientAddress,
        groups: parsedGroups,
      });
      setAdding(false);
    });
  };

  const handleCopyConfig = () => {
    void copyText(clientConfig)
      .then(() => notice(t('copied')))
      .catch(() => notice(t('nativeError'), 'error'));
  };

  const handleConfirmRemove = () => {
    void runMutation(async () => {
      if (removingTarget === '*') {
        await client.clear_vpn_portal_clients(id);
      } else if (removingTarget) {
        await client.remove_vpn_portal_client(id, removingTarget);
      }
      setRemovingTarget(undefined);
    });
  };

  if (!portal) {
    return (
      <>
        {error && <Alert tone="error">{error}</Alert>}
        <Empty title={t('resourceUnavailable')} />
      </>
    );
  }

  return (
    <div className="form-stack">
      {error && <Alert tone="error">{error}</Alert>}

      <div className="toolbar">
        <h3>{t('portal')}</h3>
        {!readOnly && portal.listener && (
          <div className="actions">
            <Button
              icon="plus"
              disabled={busy || clients.length >= MAX_PORTAL_CLIENTS}
              onClick={openAddDialog}
            >
              {t('addClient')}
            </Button>
            <Button
              tone="danger"
              disabled={busy || !clients.length}
              onClick={() => setRemovingTarget('*')}
            >
              {t('clearClients')}
            </Button>
          </div>
        )}
      </div>

      <div className="table-wrap">
        <table className="data-table">
          <thead>
            <tr>
              <th>{t('clientName')}</th>
              <th>{t('clientIp')}</th>
              <th>{t('clientGroups')}</th>
              <th>{t('actions')}</th>
            </tr>
          </thead>
          <tbody>
            {clients.map(item => (
              <tr key={item.name}>
                <td>{item.name}</td>
                <td>{item.virtual_ip}</td>
                <td>{item.groups?.join(', ') || '—'}</td>
                <td>
                  <div className="actions">
                    <Button
                      icon="download"
                      onClick={() => setSelectedClientName(item.name)}
                    >
                      {t('clientConfig')}
                    </Button>
                    {!readOnly && (
                      <Button
                        icon="trash"
                        tone="danger"
                        disabled={busy}
                        aria-label={t('removeClient')}
                        onClick={() => setRemovingTarget(item.name)}
                      />
                    )}
                  </div>
                </td>
              </tr>
            ))}
          </tbody>
        </table>
      </div>

      {!clients.length && <Empty title={t('noClients')} />}

      <Dialog
        open={adding}
        title={t('addClient')}
        onClose={() => {
          if (!busy) setAdding(false);
        }}
        footer={
          <>
            <Button tone="ghost" disabled={busy} onClick={() => setAdding(false)}>
              {t('cancel')}
            </Button>
            <Button disabled={!canAddClient || busy} onClick={handleAddClient}>
              {t('save')}
            </Button>
          </>
        }
      >
        <Field label={t('clientName')}>
          <input
            value={clientName}
            onChange={event => setClientName(event.target.value)}
          />
        </Field>
        <Field label={t('clientIp')}>
          <input
            value={clientAddress}
            onChange={event => setClientAddress(event.target.value)}
          />
        </Field>
        <Field label={t('clientGroups')}>
          <input
            value={clientGroups}
            onChange={event => setClientGroups(event.target.value)}
          />
        </Field>
      </Dialog>

      <Dialog
        open={!!selectedClientName}
        title={t('clientConfig')}
        onClose={() => {
          setSelectedClientName('');
          setCustomEndpoint('');
        }}
        footer={
          <Button icon="copy" disabled={!clientConfig} onClick={handleCopyConfig}>
            {t('copy')}
          </Button>
        }
      >
        <Field label={t('endpoint')}>
          <input
            value={customEndpoint || automaticEndpoint}
            onChange={event => setCustomEndpoint(event.target.value)}
          />
        </Field>
        {qrDataUrl && (
          <img className="portal-qr" src={qrDataUrl} alt={t('clientConfig')} />
        )}
        <pre className="code-block">{clientConfig || '—'}</pre>
      </Dialog>

      <Dialog
        open={!!removingTarget}
        title={t('removeClient')}
        onClose={() => {
          if (!busy) setRemovingTarget(undefined);
        }}
        footer={
          <>
            <Button
              tone="ghost"
              disabled={busy}
              onClick={() => setRemovingTarget(undefined)}
            >
              {t('cancel')}
            </Button>
            <Button tone="danger" busy={busy} onClick={handleConfirmRemove}>
              {t('confirm')}
            </Button>
          </>
        }
      >
        <p>{t(removingTarget === '*' ? 'confirmClear' : 'confirmDelete')}</p>
      </Dialog>
    </div>
  );
}
