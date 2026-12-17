import { useEffect, useMemo, useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { currentLocale } from '../lib/i18n';
import type ApiClient from '../lib/api';
import type { NetworkMeta } from '../../../frontend-lib/src/modules/api';
import { NetworkTypes, Utils } from '../lib/shared';
import { errorDescriptor, type ErrorDescriptor, useResource } from '../lib/hooks';
import { instanceRuntimeState } from '../lib/instance-runtime-state';
import { devicePath, navigate, networkPath } from '../lib/router';
import { Alert, Button, Dialog, Empty, Panel, Status, Tabs, useNotice } from '../components/ui';
import { ConnectionLogs } from '../components/ConnectionLogs';
import { TunnelEvents } from '../components/TunnelEvents';
import { ManagementStatus } from '../components/ManagementStatus';
import { InstanceConfigEditor } from '../components/InstanceConfigEditor';
import {
  InstanceAcl,
  InstanceLogger,
  InstanceNodeInfo,
  InstancePeers,
  InstanceRoutes,
  InstanceRunningConfig,
} from '../components/InstanceRuntimePanels';
import { NodeMetrics } from '../components/NodeMetrics';
import {
  canChangeInstanceState,
  canDeleteInstance,
  canEditInstance,
  normalizeInstanceMeta,
} from '../components/InstancePermissions';
import { supportsUplinkSelectionForOs } from '../../../frontend-lib/src/modules/uplinkCapabilities';

interface DevicePageProps {
  api: ApiClient;
  deviceId: string;
  instanceId?: string;
  onTitleChange?: (label: string, instance?: string) => void;
}

interface InstanceRow {
  id: string;
  running: boolean;
  meta?: NetworkMeta & { instance_name?: string };
  centralName?: string;
}

type InstanceAction = 'edit' | 'new' | 'stop' | 'start' | 'delete';

const UUID_PATTERN = /^[a-f\d]{8}-(?:[a-f\d]{4}-){3}[a-f\d]{12}$/i;

function formatUuid(value: Utils.UUID | string): string {
  return typeof value === 'string' ? value.toLowerCase() : Utils.UuidToStr(value);
}

function isValidUuid(value: string): boolean {
  return UUID_PATTERN.test(value);
}

export function DevicePage({
  api,
  deviceId,
  instanceId,
  onTitleChange,
}: DevicePageProps) {
  const { t } = useTranslation(['devices', 'tunnel-events']);
  const remoteClient = useMemo(() => api.get_remote_client(deviceId), [api, deviceId]);

  const devicesResource = useResource(
    () => api.list_machines().then(rows => rows.map(Utils.buildDeviceInfo)),
    `device:${deviceId}`,
    6000,
  );
  const runtimeInfosResource = useResource(
    () => api.get_node_runtime_infos(deviceId),
    `instance-runtime:${deviceId}`,
    6000,
  );
  const instancesResource = useResource(async () => {
    const [instanceIds, consoleInfo] = await Promise.all([
      remoteClient.list_network_instance_ids(),
      api.get_console_info(),
    ]);
    const runningIdSet = new Set((instanceIds.running_inst_ids ?? []).map(formatUuid));
    const allIds = [
      ...new Set([
        ...runningIdSet,
        ...(instanceIds.disabled_inst_ids ?? []).map(formatUuid),
      ]),
    ].filter(isValidUuid);

    const [metadata, networks] = await Promise.all([
      allIds.length
        ? remoteClient.get_network_metas(allIds)
        : Promise.resolve({ metas: {} as Record<string, NetworkMeta> }),
      consoleInfo.webhook_auth ? Promise.resolve([]) : api.list_networks(),
    ]);

    const centralNameById = new Map(
      networks.map(network => [
        network.network_id.toLowerCase(),
        network.display_name || network.network_id,
      ]),
    );

    return allIds
      .map(
        id =>
          ({
            id,
            running: runningIdSet.has(id),
            meta: normalizeInstanceMeta(metadata.metas[id]),
            centralName: centralNameById.get(id),
          }) as InstanceRow,
      )
      .sort(
        (left, right) =>
          Number(right.running) - Number(left.running) ||
          (left.meta?.network_name ?? left.id).localeCompare(
            right.meta?.network_name ?? right.id,
          ),
      );
  }, `instances:${deviceId}`, 6000);

  const currentDevice = devicesResource.data?.find(row => row.machine_id === deviceId);
  const instanceRows =
    instancesResource.data ??
    (currentDevice?.running_network_instances ?? []).map(
      id => ({ id, running: true }) as InstanceRow,
    );
  const selectedInstanceId = instanceId?.toLowerCase() ?? instanceRows[0]?.id;
  const selectedInstance = instanceRows.find(row => row.id === selectedInstanceId);
  const isDeviceOnline = !!currentDevice?.online;

  const [activeTab, setActiveTab] = useState('overview');
  const [pendingAction, setPendingAction] = useState<InstanceAction>();
  const [actionTarget, setActionTarget] = useState<InstanceRow>();
  const [isBusy, setIsBusy] = useState(false);
  const [actionFailure, setActionFailure] = useState<ErrorDescriptor>();
  const actionLockRef = useRef(false);
  const notice = useNotice();

  const errorText = actionFailure
    ? t(actionFailure.key, { ns: actionFailure.ns, ...actionFailure.values })
    : '';

  useEffect(() => {
    setActiveTab('overview');
    setPendingAction(undefined);
    setActionTarget(undefined);
    setActionFailure(undefined);
  }, [deviceId, instanceId]);

  const handleRefresh = () => {
    api.clear_snapshots();
    devicesResource.refresh();
    instancesResource.refresh();
    runtimeInfosResource.refresh();
  };

  const openActionDialog = (kind: InstanceAction, row?: InstanceRow) => {
    setActionFailure(undefined);
    setPendingAction(kind);
    setActionTarget(
      row ?? { id: NetworkTypes.DEFAULT_NETWORK_CONFIG().instance_id, running: false },
    );
  };

  // 执行写操作前再次拉取最新状态，避免误操作中心托管实例或过期权限状态
  const verifyActionPermission = async (row: InstanceRow, kind: InstanceAction) => {
    api.clear_snapshots();
    const [instanceIds, metas, consoleInfo] = await Promise.all([
      remoteClient.list_network_instance_ids(),
      remoteClient.get_network_metas(kind === 'new' ? [] : [row.id]),
      api.get_console_info(),
    ]);
    const networks = consoleInfo.webhook_auth ? [] : await api.list_networks();
    if (networks.some(network => network.network_id.toLowerCase() === row.id)) {
      throw new Error('central-managed');
    }

    const exists = [
      ...(instanceIds.running_inst_ids ?? []),
      ...(instanceIds.disabled_inst_ids ?? []),
    ].some(id => formatUuid(id) === row.id);

    if (kind === 'new') {
      if (exists) {
        throw new Error('instance-already-exists');
      }
      return;
    }

    const latestRow: InstanceRow = {
      ...row,
      meta: normalizeInstanceMeta(metas.metas[row.id]),
      centralName: undefined,
    };
    const allowed =
      kind === 'delete'
        ? canDeleteInstance(latestRow)
        : kind === 'stop' || kind === 'start'
          ? canChangeInstanceState(latestRow, kind === 'stop')
          : canEditInstance(latestRow);

    if (!exists || !allowed) {
      throw new Error('permission-changed');
    }
  };

  const executePendingAction = async () => {
    if (!pendingAction || !actionTarget || actionLockRef.current) {
      return;
    }

    actionLockRef.current = true;
    setIsBusy(true);
    setActionFailure(undefined);
    try {
      await verifyActionPermission(actionTarget, pendingAction);
      if (pendingAction === 'delete') {
        await remoteClient.delete_network(actionTarget.id);
      } else {
        await remoteClient.update_network_instance_state(
          actionTarget.id,
          pendingAction === 'stop',
        );
      }

      const wasDeleted = pendingAction === 'delete';
      const noticeKey = wasDeleted
        ? 'notice.deleted'
        : pendingAction === 'stop'
          ? 'notice.stopped'
          : 'notice.started';

      setPendingAction(undefined);
      setActionTarget(undefined);
      handleRefresh();
      notice({ ns: 'devices', key: noticeKey });
      if (wasDeleted && selectedInstanceId === actionTarget.id) {
        navigate(devicePath(deviceId));
      }
    } catch (failure) {
      setActionFailure(errorDescriptor(failure));
    } finally {
      actionLockRef.current = false;
      setIsBusy(false);
    }
  };

  useEffect(() => {
    const deviceTitle = currentDevice?.alias || currentDevice?.hostname || deviceId;
    const instanceTitle =
      selectedInstance?.meta?.instance_name ||
      selectedInstance?.meta?.network_name ||
      selectedInstanceId;
    onTitleChange?.(deviceTitle, instanceTitle);
  }, [
    currentDevice?.alias,
    currentDevice?.hostname,
    deviceId,
    selectedInstance?.meta?.instance_name,
    selectedInstance?.meta?.network_name,
    selectedInstanceId,
    onTitleChange,
  ]);

  const isRuntimeInfoStale =
    !isDeviceOnline ||
    !!devicesResource.error ||
    !!instancesResource.error ||
    !!runtimeInfosResource.error;

  const getInstanceRuntimeState = (id: string) =>
    instanceRuntimeState(runtimeInfosResource.data?.[id], isRuntimeInfoStale);

  const selectedRuntimeState = selectedInstance
    ? getInstanceRuntimeState(selectedInstance.id)
    : 'unknown';
  const isRuntimeAvailable = selectedRuntimeState === 'running';

  const tabs = [
    { id: 'overview', label: t('tabs.overview') },
    { id: 'metrics', label: t('tabs.metrics') },
    { id: 'peers', label: t('tabs.peers') },
    { id: 'tunnel-events', label: t('tunnel-events:title') },
    { id: 'routes', label: t('tabs.routes') },
    { id: 'acl', label: t('tabs.acl') },
    { id: 'toml', label: t('tabs.toml') },
    { id: 'logger', label: t('tabs.logger') },
  ];

  const closeActionDialog = () => {
    if (!isBusy) {
      setPendingAction(undefined);
      setActionTarget(undefined);
      setActionFailure(undefined);
    }
  };

  const actionDialogTitle =
    pendingAction === 'new'
      ? t('instance.newDialog')
      : pendingAction === 'edit'
        ? t('instance.editDialog')
        : pendingAction === 'delete'
          ? t('actions.deleteInstance')
          : pendingAction === 'stop'
            ? t('actions.stopInstance')
            : t('actions.startInstance');

  return (
    <div className="page stack">
      <header className="page-heading">
        <div className="entity-secondary mono">{deviceId}</div>
        <div className="actions">
          <ManagementStatus
            online={currentDevice?.online}
            unknown={!!devicesResource.error}
          />
          <Button
            icon="refresh"
            tone="ghost"
            busy={devicesResource.loading || instancesResource.loading}
            onClick={handleRefresh}
          >
            {t('actions.refresh')}
          </Button>
          <Button
            icon="plus"
            disabled={!currentDevice || !!instancesResource.error || isBusy}
            onClick={() => openActionDialog('new')}
          >
            {t('actions.newInstance')}
          </Button>
        </div>
      </header>

      {devicesResource.error && <Alert tone="error">{devicesResource.error}</Alert>}
      {instancesResource.error && (
        <Alert tone="error">
          {t('instance.listFailure', { error: instancesResource.error })}
        </Alert>
      )}
      {runtimeInfosResource.error && <Alert tone="error">{runtimeInfosResource.error}</Alert>}

      <Panel
        title={t('instance.title')}
        action={
          <span className="muted">
            {t('instance.count', {
              count: instanceRows.length,
              countFormatted: instanceRows.length.toLocaleString(currentLocale()),
            })}
          </span>
        }
      >
        {instancesResource.loading && !instancesResource.data && !instanceRows.length ? (
          <p className="loading" role="status">
            {t('instance.loading')}
          </p>
        ) : instanceRows.length ? (
          <div className="table-wrap">
            <table className="data-table">
              <thead>
                <tr>
                  <th>{t('labels.instance')}</th>
                  <th>{t('labels.status')}</th>
                  <th>{t('labels.management')}</th>
                  <th>{t('labels.actions')}</th>
                </tr>
              </thead>
              <tbody>
                {instanceRows.map(row => {
                  const rowRuntimeState = getInstanceRuntimeState(row.id);
                  const rowStatusLabel =
                    rowRuntimeState === 'failed'
                      ? t('instance.runtimeFailed')
                      : rowRuntimeState === 'unknown'
                        ? t('instance.runtimeUnknown')
                        : undefined;
                  const isRowSelected = selectedInstanceId === row.id;

                  return (
                    <tr key={row.id} className={isRowSelected ? 'selected-row' : undefined}>
                      <td>
                        <a
                          className="entity-name"
                          href={`#${devicePath(deviceId, row.id)}`}
                          aria-current={isRowSelected ? 'page' : undefined}
                        >
                          {row.meta?.instance_name ||
                            row.meta?.network_name ||
                            row.id.slice(0, 8)}
                        </a>
                        <div className="entity-secondary mono">{row.id}</div>
                      </td>
                      <td>
                        <Status state={rowRuntimeState} label={rowStatusLabel} />
                      </td>
                      <td>
                        {row.centralName ? (
                          <a href={`#${networkPath(row.id)}`}>
                            {t('central.memberLabel', { name: row.centralName })}
                          </a>
                        ) : !row.meta ? (
                          t('instance.checkPermissions')
                        ) : !canEditInstance(row) ? (
                          t('instance.readOnly')
                        ) : (
                          t('instance.deviceManaged')
                        )}
                      </td>
                      <td>
                        <div className="actions">
                          <Button
                            tone="ghost"
                            icon="edit"
                            disabled={!canEditInstance(row) || isBusy}
                            aria-label={t('instance.editAria', {
                              name: row.meta?.network_name || row.id,
                            })}
                            onClick={() => openActionDialog('edit', row)}
                          />
                          <Button
                            tone="ghost"
                            icon={row.running ? 'pause' : 'play'}
                            disabled={
                              !canChangeInstanceState(row, row.running) ||
                              !isDeviceOnline ||
                              isBusy
                            }
                            aria-label={
                              row.running
                                ? t('actions.stopInstance')
                                : t('actions.startInstance')
                            }
                            onClick={() => openActionDialog(row.running ? 'stop' : 'start', row)}
                          />
                          <Button
                            tone="danger"
                            icon="trash"
                            disabled={!canDeleteInstance(row) || isBusy}
                            aria-label={t('actions.deleteInstance')}
                            onClick={() => openActionDialog('delete', row)}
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
            title={t('instance.none')}
            action={
              <Button
                icon="plus"
                disabled={!currentDevice || !!instancesResource.error}
                onClick={() => openActionDialog('new')}
              >
                {t('actions.newInstance')}
              </Button>
            }
          />
        )}
      </Panel>

      {selectedInstanceId && !selectedInstance && instancesResource.data ? (
        <Empty title={t('instance.missing')} />
      ) : selectedInstance ? (
        <>
          <div className="toolbar">
            <div>
              <h2>
                {selectedInstance.meta?.instance_name ||
                  selectedInstance.meta?.network_name ||
                  t('instance.detail')}
              </h2>
              <p className="muted small mono">{selectedInstance.id}</p>
            </div>
            {selectedInstance.centralName && (
              <a className="button" href={`#${networkPath(selectedInstance.id)}`}>
                {t('central.open')}
              </a>
            )}
          </div>

          <Tabs items={tabs} value={activeTab} onChange={setActiveTab} />

          <div
            role="tabpanel"
            aria-label={tabs.find(item => item.id === activeTab)?.label}
          >
            {activeTab === 'tunnel-events' ? (
              <TunnelEvents
                key={selectedInstance.id}
                api={api}
                deviceId={deviceId}
                instanceId={selectedInstance.id}
              />
            ) : !isRuntimeAvailable ? (
              <Panel>
                <Empty
                  title={
                    selectedRuntimeState === 'unknown'
                      ? t('instance.runtimeUnknown')
                      : selectedRuntimeState === 'failed'
                        ? t('instance.runtimeFailed')
                        : t('instance.notRunning')
                  }
                  action={
                    selectedRuntimeState === 'stopped' &&
                    canEditInstance(selectedInstance) &&
                    isDeviceOnline ? (
                      <Button
                        icon="play"
                        onClick={() => openActionDialog('start', selectedInstance)}
                      >
                        {t('actions.startInstance')}
                      </Button>
                    ) : undefined
                  }
                />
              </Panel>
            ) : (
              <>
                {activeTab === 'overview' && (
                  <InstanceNodeInfo
                    key={selectedInstance.id}
                    api={api}
                    deviceId={deviceId}
                    instanceId={selectedInstance.id}
                  />
                )}
                {activeTab === 'metrics' && (
                  <Panel title={t('tabs.metrics')}>
                    <NodeMetrics
                      key={`${deviceId}:${selectedInstance.id}`}
                      api={api}
                      machineId={deviceId}
                      instanceId={selectedInstance.id}
                      online={isDeviceOnline}
                      nodeName={currentDevice?.alias || currentDevice?.hostname}
                    />
                  </Panel>
                )}
                {activeTab === 'peers' && (
                  <InstancePeers
                    key={selectedInstance.id}
                    api={api}
                    deviceId={deviceId}
                    instanceId={selectedInstance.id}
                  />
                )}
                {activeTab === 'routes' && (
                  <InstanceRoutes
                    key={selectedInstance.id}
                    api={api}
                    deviceId={deviceId}
                    instanceId={selectedInstance.id}
                  />
                )}
                {activeTab === 'acl' && (
                  <InstanceAcl
                    key={selectedInstance.id}
                    api={api}
                    deviceId={deviceId}
                    instanceId={selectedInstance.id}
                  />
                )}
                {activeTab === 'toml' && (
                  <InstanceRunningConfig
                    key={selectedInstance.id}
                    api={api}
                    deviceId={deviceId}
                    instanceId={selectedInstance.id}
                  />
                )}
                {activeTab === 'logger' && (
                  <InstanceLogger api={api} deviceId={deviceId} />
                )}
              </>
            )}
          </div>
        </>
      ) : null}

      <ConnectionLogs key={deviceId} api={api} deviceId={deviceId} />

      <Dialog
        open={!!pendingAction && !!actionTarget}
        title={actionDialogTitle}
        onClose={closeActionDialog}
        wide={pendingAction === 'new' || pendingAction === 'edit'}
      >
        {(pendingAction === 'new' || pendingAction === 'edit') && actionTarget ? (
          <InstanceConfigEditor
            key={`${deviceId}:${actionTarget.id}`}
            remote={remoteClient}
            instanceId={actionTarget.id}
            isNew={pendingAction === 'new'}
            online={isDeviceOnline}
            supportsUplinkSelection={supportsUplinkSelectionForOs(
              currentDevice?.device_os?.os_type,
            )}
            onBusyChange={setIsBusy}
            checkPermission={() => verifyActionPermission(actionTarget, pendingAction)}
            onSaved={mode => {
              setPendingAction(undefined);
              setActionTarget(undefined);
              handleRefresh();
              notice({
                ns: 'devices',
                key: mode === 'run' ? 'notice.configRun' : 'notice.configSaved',
              });
              navigate(devicePath(deviceId, actionTarget.id));
            }}
          />
        ) : (
          <>
            {errorText && <Alert tone="error">{errorText}</Alert>}
            <p>
              {pendingAction === 'delete'
                ? t('instance.deleteHint')
                : pendingAction === 'stop'
                  ? t('instance.stopHint')
                  : t('instance.startHint')}
            </p>
            <p className="mono">{actionTarget?.id}</p>
            <div className="actions end">
              <Button tone="ghost" disabled={isBusy} onClick={closeActionDialog}>
                {t('actions.cancel')}
              </Button>
              <Button
                tone={pendingAction === 'delete' ? 'danger' : 'primary'}
                busy={isBusy}
                onClick={executePendingAction}
              >
                {pendingAction === 'delete'
                  ? t('actions.confirmDelete')
                  : pendingAction === 'stop'
                    ? t('actions.confirmStop')
                    : t('actions.confirmStart')}
              </Button>
            </div>
          </>
        )}
      </Dialog>
    </div>
  );
}

export default DevicePage;
