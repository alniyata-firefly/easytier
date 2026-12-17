import { useEffect, useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import ApiClient, { type CentralNetworkDetail, type ConsoleInfo } from '../lib/api';
import { useResource } from '../lib/hooks';
import { navigate } from '../lib/router';
import { Alert, Button, Dialog, Empty, Panel, Status, Tabs, useNotice } from '../components/ui';
import {
  NetworkSettingsForm,
  errorMessage,
  networkMethodName,
} from '../components/NetworkSettingsForm';
import { NetworkMembers } from '../components/NetworkMembers';
import { CredentialPanel } from '../components/CredentialPanel';
import { AclPolicyPanel } from '../components/AclPolicyPanel';
import { NetworkObservability } from '../components/NetworkObservability';

interface NetworkPageProps {
  api: ApiClient;
  networkId: string;
  consoleInfo: ConsoleInfo;
  onTitleChange?: (label: string) => void;
}

export function NetworkPage({
  api,
  networkId,
  consoleInfo,
  onTitleChange,
}: NetworkPageProps) {
  const { t } = useTranslation('networks');
  const networkResource = useResource(
    () => api.get_network(networkId),
    `network:${networkId}`,
    5000,
  );
  const membersResource = useResource(
    () => api.list_network_members(networkId),
    `network-members:${networkId}`,
    5000,
  );
  const gatewayResource = useResource(() => api.get_gateway_info(), 'network-page-gateway');

  const [activeTab, setActiveTab] = useState('members');
  const [settingsRevision, setSettingsRevision] = useState(0);
  const [settingsSnapshot, setSettingsSnapshot] = useState<CentralNetworkDetail>();
  const [isRestoring, setIsRestoring] = useState(false);
  const [restoreError, setRestoreError] = useState<unknown>(null);
  const restoreRequestRef = useRef(0);
  const [isBusy, setIsBusy] = useState(false);
  const [isDeleteOpen, setIsDeleteOpen] = useState(false);
  const [deleteError, setDeleteError] = useState<unknown>(null);
  const notice = useNotice();

  useEffect(() => {
    setActiveTab('members');
    setIsDeleteOpen(false);
    setDeleteError(null);
    setSettingsRevision(0);
    setSettingsSnapshot(undefined);
    setRestoreError(null);
    setIsRestoring(false);
    return () => {
      restoreRequestRef.current++;
    };
  }, [networkId]);

  const handleRefresh = () => {
    api.clear_snapshots();
    networkResource.refresh();
    membersResource.refresh();
  };

  const handleTabChange = (nextTab: string) => {
    if (nextTab !== 'settings') {
      restoreRequestRef.current++;
      setSettingsSnapshot(undefined);
      setRestoreError(null);
      setIsRestoring(false);
    }
    setActiveTab(nextTab);
  };

  // 使用递增请求序号丢弃切页或切网络后的过期恢复结果
  const handleRestoreSettings = async () => {
    if (isBusy || isRestoring) {
      return;
    }

    const requestId = ++restoreRequestRef.current;
    setIsRestoring(true);
    setRestoreError(null);
    try {
      const latestNetwork = await api.get_network(networkId);
      if (requestId !== restoreRequestRef.current) {
        return;
      }

      setSettingsSnapshot(latestNetwork);
      setSettingsRevision(value => value + 1);
      networkResource.refresh();
      gatewayResource.refresh();
    } catch (failure) {
      if (requestId === restoreRequestRef.current) {
        setRestoreError(failure);
      }
    } finally {
      if (requestId === restoreRequestRef.current) {
        setIsRestoring(false);
      }
    }
  };

  const handleDeleteNetwork = async () => {
    setIsBusy(true);
    setDeleteError(null);
    try {
      await api.delete_network(networkId);
      setIsDeleteOpen(false);
      notice({ key: 'detail.deleted', ns: 'networks' }, 'success');
      navigate('/h/networks');
    } catch (failure) {
      setDeleteError(failure);
    } finally {
      setIsBusy(false);
    }
  };

  const network = networkResource.data;

  useEffect(() => {
    onTitleChange?.(network?.display_name ?? '');
  }, [network?.display_name, onTitleChange]);

  if (consoleInfo.webhook_auth) {
    return <Empty title={t('detail.externalTitle')} />;
  }

  if (!network) {
    return (
      <div className="page">
        <header className="page-heading">
          <div />
          <Button tone="ghost" onClick={() => navigate('/h/networks')}>
            {t('detail.back')}
          </Button>
        </header>
        {networkResource.loading ? (
          <Panel>
            <p role="status" className="loading-lines">
              {t('list.loading')}
            </p>
          </Panel>
        ) : (
          <>
            {networkResource.error && <Alert tone="error">{networkResource.error}</Alert>}
            <Empty
              title={t('detail.unavailable')}
              action={<Button onClick={handleRefresh}>{t('actions.retry')}</Button>}
            />
          </>
        )}
      </div>
    );
  }

  const tabs = [
    { id: 'members', label: t('tabs.members'), count: membersResource.data?.members.length },
    { id: 'observability', label: t('tabs.observability') },
    { id: 'acl', label: t('tabs.acl') },
    ...(network.secure_mode ? [{ id: 'credentials', label: t('tabs.credentials') }] : []),
    { id: 'settings', label: t('tabs.settings') },
  ];
  const currentTab = tabs.some(item => item.id === activeTab) ? activeTab : 'members';
  const currentTabLabel = tabs.find(item => item.id === currentTab)?.label;

  return (
    <div className="page network-page">
      <header className="page-heading">
        <div>
          <div className="entity-facts">
            <span>{networkMethodName(network.networking_method)}</span>
            {network.virtual_cidr && <span className="mono">{network.virtual_cidr}</span>}
            <span>{t(network.prefer_ipv6 ? 'preference.ipv6' : 'preference.default')}</span>
          </div>
        </div>
        <Button
          tone="ghost"
          icon="refresh"
          busy={networkResource.loading || membersResource.loading}
          onClick={handleRefresh}
        >
          {t('actions.refresh')}
        </Button>
      </header>

      {networkResource.error && (
        <Alert tone="error">
          {t('detail.refreshFailed', { error: networkResource.error })}
          <Button tone="ghost" onClick={networkResource.refresh}>
            {t('actions.retry')}
          </Button>
        </Alert>
      )}

      <div className="deployment-summary" role="status">
        <span>{t('detail.deployment')}</span>
        <Status
          state={networkResource.error ? 'unknown' : network.deployment?.state ?? 'unknown'}
        />
        {network.deployment?.gateway && (
          <>
            <span className="muted">{t('detail.gateway')}</span>
            <Status
              state={networkResource.error ? 'unknown' : network.deployment.gateway.state}
            />
            <Status
              state={
                networkResource.error
                  ? 'unknown'
                  : network.deployment.gateway.running
                    ? 'running'
                    : 'stopped'
              }
            />
          </>
        )}
      </div>

      {network.deployment?.gateway?.last_error && (
        <Alert tone="warning">
          {t('detail.gatewayError', { error: network.deployment.gateway.last_error })}
        </Alert>
      )}

      <Tabs items={tabs} value={currentTab} onChange={handleTabChange} />

      <div className="tab-content" role="tabpanel" aria-label={currentTabLabel}>
        {currentTab === 'members' && (
          <>
            {membersResource.error && (
              <Alert tone="error">
                {t('detail.membersReadFailed', { error: membersResource.error })}
                <Button tone="ghost" onClick={membersResource.refresh}>
                  {t('actions.retry')}
                </Button>
              </Alert>
            )}
            {membersResource.loading && !membersResource.data ? (
              <Panel>
                <p className="loading-lines" role="status">
                  {t('detail.membersLoading')}
                </p>
              </Panel>
            ) : membersResource.data ? (
              <NetworkMembers
                api={api}
                network={network}
                members={membersResource.data.members}
                temporaryPeers={membersResource.data.temporary_peers}
                loading={membersResource.loading}
                managementUnknown={!!membersResource.error}
                onChanged={handleRefresh}
                onObserve={() => setActiveTab('observability')}
              />
            ) : (
              <Empty
                title={t('detail.membersUnavailable')}
                action={
                  <Button onClick={membersResource.refresh}>{t('actions.retry')}</Button>
                }
              />
            )}
          </>
        )}

        {currentTab === 'observability' && (
          <>
            {membersResource.error && (
              <Alert tone="warning">
                {t('detail.membersRefreshFailed')}
                <Button tone="ghost" onClick={membersResource.refresh}>
                  {t('actions.retry')}
                </Button>
              </Alert>
            )}
            <NetworkObservability
              api={api}
              networkId={networkId}
              members={membersResource.data?.members ?? []}
              managementUnknown={!!membersResource.error}
              gateway={
                network.networking_method === 'Gateway'
                  ? network.deployment?.gateway
                  : undefined
              }
            />
          </>
        )}

        {currentTab === 'acl' && (
          <AclPolicyPanel
            api={api}
            networkId={networkId}
            members={membersResource.data?.members ?? []}
            onChanged={handleRefresh}
          />
        )}

        {currentTab === 'credentials' && (
          <CredentialPanel
            api={api}
            network={network}
            gateway={gatewayResource.data}
            onChanged={handleRefresh}
          />
        )}

        {currentTab === 'settings' && (
          <>
            <Panel title={t('settings.title')}>
              <NetworkSettingsForm
                key={`${networkId}:${settingsRevision}`}
                network={
                  settingsSnapshot?.network_id === networkId ? settingsSnapshot : network
                }
                gateway={gatewayResource.data}
                busy={isBusy || isRestoring || gatewayResource.loading}
                onSave={async (settings, secret) => {
                  setIsBusy(true);
                  setRestoreError(null);
                  try {
                    await api.update_network(networkId, settings, secret);
                    handleRefresh();
                    notice({ key: 'settings.saved', ns: 'networks' }, 'success');
                  } finally {
                    setIsBusy(false);
                  }
                }}
              />
              <div className="form-actions">
                <Button
                  tone="ghost"
                  disabled={isBusy}
                  busy={isRestoring}
                  onClick={handleRestoreSettings}
                >
                  {t('settings.restore')}
                </Button>
              </div>
              {restoreError !== null && (
                <Alert tone="error">
                  {t('settings.restoreFailed', { error: errorMessage(restoreError) })}
                </Alert>
              )}
              {gatewayResource.error && (
                <Alert tone="warning">
                  {t('detail.gatewayReadFailed', { error: gatewayResource.error })}
                  <Button tone="ghost" onClick={gatewayResource.refresh}>
                    {t('actions.retryRead')}
                  </Button>
                </Alert>
              )}
            </Panel>

            <Panel title={t('detail.deleteTitle')}>
              <Button
                tone="danger"
                icon="trash"
                onClick={() => {
                  setDeleteError(null);
                  setIsDeleteOpen(true);
                }}
              >
                {t('detail.deleteAction')}
              </Button>
            </Panel>
          </>
        )}
      </div>

      <Dialog
        open={isDeleteOpen}
        title={t('detail.deleteTitle')}
        onClose={() => {
          if (!isBusy) {
            setIsDeleteOpen(false);
          }
        }}
        footer={
          <>
            <Button tone="ghost" onClick={() => setIsDeleteOpen(false)} disabled={isBusy}>
              {t('actions.cancel')}
            </Button>
            <Button tone="danger" busy={isBusy} onClick={handleDeleteNetwork}>
              {t('detail.deleteConfirm')}
            </Button>
          </>
        }
      >
        <p>
          {t('detail.deletePrompt', {
            name: network.display_name,
            count: network.member_count,
          })}
        </p>
        {deleteError !== null && <Alert tone="error">{errorMessage(deleteError)}</Alert>}
      </Dialog>
    </div>
  );
}

export default NetworkPage;
