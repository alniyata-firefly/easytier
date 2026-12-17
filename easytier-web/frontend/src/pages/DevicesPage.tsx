import { useMemo, useState, type FormEvent } from 'react';
import { useTranslation } from 'react-i18next';
import { currentLocale } from '../lib/i18n';
import type ApiClient from '../lib/api';
import type { ConsoleInfo } from '../lib/api';
import { Utils } from '../lib/shared';
import { errorDescriptor, type ErrorDescriptor, useResource } from '../lib/hooks';
import { devicePath } from '../lib/router';
import { Alert, Button, Dialog, Empty, Field, Icon, Panel, useNotice } from '../components/ui';
import { ConnectionLogs } from '../components/ConnectionLogs';
import { ManagementStatus } from '../components/ManagementStatus';
import { DeviceRebindRequests } from '../components/DeviceRebindRequests';

interface DevicesPageProps {
  api: ApiClient;
  consoleInfo?: Pick<ConsoleInfo, 'webhook_auth'>;
}

type DeviceDialogAction = 'alias' | 'delete';

function readInitialSearchQuery(): string {
  return new URLSearchParams(window.location.hash.split('?')[1] ?? '').get('q') ?? '';
}

export function DevicesPage({ api, consoleInfo }: DevicesPageProps) {
  const { t } = useTranslation('devices');
  const devicesResource = useResource(
    () => api.list_machines().then(rows => rows.map(Utils.buildDeviceInfo)),
    'devices',
    6000,
  );
  const blockedResource = useResource(
    () => api.list_blocked_devices(),
    'blocked-devices',
    20000,
  );
  const isLocalAuth = consoleInfo?.webhook_auth === false;
  const rebindResource = useResource(
    () => (isLocalAuth ? api.list_device_rebind_requests() : Promise.resolve([])),
    `device-rebind-requests:${isLocalAuth}`,
    isLocalAuth ? 6000 : 0,
  );

  const handleRefreshAll = () => {
    api.clear_snapshots();
    devicesResource.refresh();
    blockedResource.refresh();
    rebindResource.refresh();
  };

  const [isLogsOpen, setIsLogsOpen] = useState(false);
  const [searchQuery, setSearchQuery] = useState(readInitialSearchQuery);
  const [targetDevice, setTargetDevice] = useState<Utils.DeviceInfo>();
  const [dialogAction, setDialogAction] = useState<DeviceDialogAction>('alias');
  const [aliasInput, setAliasInput] = useState('');
  const [blockAfterDelete, setBlockAfterDelete] = useState(false);
  const [isBusy, setIsBusy] = useState(false);
  const [actionFailure, setActionFailure] = useState<ErrorDescriptor>();
  const notice = useNotice();

  const errorText = actionFailure
    ? t(actionFailure.key, { ns: actionFailure.ns, ...actionFailure.values })
    : '';

  const filteredDevices = useMemo(() => {
    const normalizedQuery = searchQuery.toLowerCase();
    return (devicesResource.data ?? [])
      .filter(row =>
        `${row.alias ?? ''} ${row.hostname ?? ''} ${row.machine_id}`
          .toLowerCase()
          .includes(normalizedQuery),
      )
      .sort(
        (left, right) =>
          Number(right.online) - Number(left.online) ||
          (left.alias || left.hostname || '').localeCompare(
            right.alias || right.hostname || '',
          ),
      );
  }, [devicesResource.data, searchQuery]);

  const openDeviceDialog = (device: Utils.DeviceInfo, kind: DeviceDialogAction) => {
    setDialogAction(kind);
    setTargetDevice(device);
    setAliasInput(device.alias ?? '');
    setBlockAfterDelete(false);
    setActionFailure(undefined);
  };

  const handleSaveDialog = async (event: FormEvent) => {
    event.preventDefault();
    if (!targetDevice || isBusy) {
      return;
    }

    setIsBusy(true);
    setActionFailure(undefined);
    try {
      if (dialogAction === 'alias') {
        await api.update_machine_alias(targetDevice.machine_id, aliasInput.trim());
      } else {
        await api.delete_machine(targetDevice.machine_id, blockAfterDelete);
      }

      setTargetDevice(undefined);
      devicesResource.refresh();
      blockedResource.refresh();
      notice({
        ns: 'devices',
        key: dialogAction === 'alias' ? 'notice.deviceNameSaved' : 'notice.deviceDeleted',
      });
    } catch (failure) {
      setActionFailure(errorDescriptor(failure));
    } finally {
      setIsBusy(false);
    }
  };

  const handleUnblockDevice = async (deviceId: string) => {
    if (isBusy) {
      return;
    }

    setIsBusy(true);
    try {
      await api.unblock_device(deviceId);
      blockedResource.refresh();
      notice({ ns: 'devices', key: 'notice.deviceAllowed' });
    } catch (failure) {
      notice(errorDescriptor(failure), 'error');
    } finally {
      setIsBusy(false);
    }
  };

  const logDevices = (devicesResource.data ?? []).map(device => ({
    id: device.machine_id,
    name: device.alias || device.hostname || device.machine_id,
  }));

  return (
    <div className="page stack">
      {devicesResource.error ? <Alert tone="error">{devicesResource.error}</Alert> : null}

      <Panel
        className="list-panel"
        title={t('page.registered')}
        action={
          <div className="list-header-actions">
            <input
              className="search-input"
              type="search"
              placeholder={t('page.searchPlaceholder')}
              aria-label={t('page.searchAria')}
              value={searchQuery}
              onChange={event => setSearchQuery(event.target.value)}
            />
            <Button icon="clock" tone="ghost" onClick={() => setIsLogsOpen(true)}>
              {t('connectionLogs.title')}
            </Button>
            <Button
              icon="refresh"
              tone="ghost"
              disabled={devicesResource.loading}
              onClick={handleRefreshAll}
            >
              {t('actions.refresh')}
            </Button>
            <a className="button" href="#/h/tokens">
              <Icon name="plus" />
              {t('actions.joinDevice')}
            </a>
          </div>
        }
      >
        {devicesResource.data === undefined && devicesResource.loading ? (
          <div className="loading" role="status">
            {t('page.loading')}
          </div>
        ) : filteredDevices.length ? (
          <div className="table-wrap">
            <table className="data-table">
              <thead>
                <tr>
                  <th>{t('labels.device')}</th>
                  <th>{t('labels.status')}</th>
                  <th>{t('page.address')}</th>
                  <th>{t('page.networkInstances')}</th>
                  <th>{t('page.coreVersion')}</th>
                  <th>{t('labels.actions')}</th>
                </tr>
              </thead>
              <tbody>
                {filteredDevices.map(device => {
                  const displayName = device.alias || device.hostname || device.machine_id;
                  const firstInstanceId = device.running_network_instances?.[0];
                  const runningCountFormatted = devicesResource.error
                    ? '—'
                    : device.running_network_count.toLocaleString(currentLocale());

                  return (
                    <tr key={device.machine_id}>
                      <td>
                        <a
                          className="device-name"
                          href={`#${devicePath(device.machine_id, firstInstanceId)}`}
                        >
                          <span className="avatar">
                            <Icon name="devices" size={18} />
                          </span>
                          <span>
                            <span className="entity-name">
                              {device.alias || device.hostname || t('labels.unnamedDevice')}
                            </span>
                            <span className="entity-secondary" style={{ display: 'block' }}>
                              {device.machine_id.slice(0, 8)}
                            </span>
                          </span>
                        </a>
                      </td>
                      <td>
                        <ManagementStatus
                          online={device.online}
                          unknown={!!devicesResource.error}
                        />
                      </td>
                      <td className="mono">{device.public_ip || '—'}</td>
                      <td>
                        {device.networks?.map(network => (
                          <a
                            className="address-chip"
                            href={`#/h/networks/${encodeURIComponent(network.network_id)}`}
                            key={network.network_id}
                          >
                            {network.display_name}
                          </a>
                        ))}
                        <div className="entity-secondary">
                          {t('page.runningCount', {
                            count: device.running_network_count,
                            countFormatted: runningCountFormatted,
                          })}
                        </div>
                      </td>
                      <td>{device.easytier_version || '—'}</td>
                      <td>
                        <div className="actions">
                          <Button
                            icon="edit"
                            tone="ghost"
                            aria-label={t('page.editNameAria', { name: displayName })}
                            onClick={() => openDeviceDialog(device, 'alias')}
                          />
                          <Button
                            icon="trash"
                            tone="danger"
                            aria-label={t('page.deleteAria', { name: displayName })}
                            onClick={() => openDeviceDialog(device, 'delete')}
                          />
                        </div>
                      </td>
                    </tr>
                  );
                })}
              </tbody>
            </table>
          </div>
        ) : (
          <Empty
            title={searchQuery ? t('page.noMatches') : t('page.noneRegistered')}
            action={
              !searchQuery ? (
                <a className="button" href="#/h/tokens">
                  {t('actions.issueToken')}
                </a>
              ) : null
            }
          />
        )}
      </Panel>

      {isLocalAuth ? (
        <DeviceRebindRequests
          api={api}
          requests={rebindResource.data}
          loading={rebindResource.loading}
          error={rebindResource.error}
          onRefresh={rebindResource.refresh}
          onResolved={handleRefreshAll}
        />
      ) : null}

      {blockedResource.data?.length ? (
        <Panel title={t('page.blocked')}>
          <div className="table-wrap">
            <table className="data-table">
              <thead>
                <tr>
                  <th>{t('labels.device')}</th>
                  <th>{t('labels.deviceId')}</th>
                  <th>{t('page.attempts')}</th>
                  <th>{t('labels.actions')}</th>
                </tr>
              </thead>
              <tbody>
                {blockedResource.data.map(device => (
                  <tr key={device.id}>
                    <td>{device.alias || device.hostname}</td>
                    <td className="mono">{device.id}</td>
                    <td>{device.attempt_count.toLocaleString(currentLocale())}</td>
                    <td>
                      <Button
                        tone="ghost"
                        disabled={isBusy}
                        onClick={() => handleUnblockDevice(device.id)}
                      >
                        {t('actions.allowDevice')}
                      </Button>
                    </td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        </Panel>
      ) : null}

      <Dialog
        open={isLogsOpen}
        title={t('connectionLogs.title')}
        onClose={() => setIsLogsOpen(false)}
        wide
      >
        {isLogsOpen && <ConnectionLogs api={api} devices={logDevices} embedded />}
      </Dialog>

      <Dialog
        open={!!targetDevice}
        title={dialogAction === 'alias' ? t('page.editName') : t('page.deleteDevice')}
        onClose={() => {
          if (!isBusy) {
            setTargetDevice(undefined);
          }
        }}
      >
        <form className="form-stack" onSubmit={handleSaveDialog}>
          {errorText ? <Alert tone="error">{errorText}</Alert> : null}

          {dialogAction === 'alias' ? (
            <Field label={t('page.name')}>
              <input
                value={aliasInput}
                onChange={event => setAliasInput(event.target.value)}
                maxLength={128}
                disabled={isBusy}
              />
            </Field>
          ) : (
            <>
              <p>
                {t('page.deleteHint', {
                  name: targetDevice?.alias || targetDevice?.hostname || targetDevice?.machine_id,
                })}
              </p>
              <label className="check-field">
                <input
                  type="checkbox"
                  checked={blockAfterDelete}
                  onChange={event => setBlockAfterDelete(event.target.checked)}
                  disabled={isBusy}
                />
                {t('page.blockAgain')}
              </label>
            </>
          )}

          <div className="actions end">
            <Button
              tone="ghost"
              disabled={isBusy}
              onClick={() => setTargetDevice(undefined)}
            >
              {t('actions.cancel')}
            </Button>
            <Button
              type="submit"
              tone={dialogAction === 'delete' ? 'danger' : 'primary'}
              busy={isBusy}
            >
              {dialogAction === 'alias' ? t('actions.saveName') : t('page.deleteDevice')}
            </Button>
          </div>
        </form>
      </Dialog>
    </div>
  );
}
