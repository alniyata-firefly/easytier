import { useMemo, useState } from 'react';
import { useTranslation } from 'react-i18next';
import ApiClient, { type ConsoleInfo } from '../lib/api';
import { useResource } from '../lib/hooks';
import { navigate, networkPath } from '../lib/router';
import { Alert, Button, Dialog, Empty, Icon, Panel, Status, useNotice } from '../components/ui';
import { NetworkSettingsForm, networkMethodName } from '../components/NetworkSettingsForm';

interface NetworksPageProps {
  api: ApiClient;
  consoleInfo: ConsoleInfo;
}

function readInitialSearchQuery(): string {
  return new URLSearchParams(window.location.hash.split('?')[1] ?? '').get('q') ?? '';
}

export function NetworksPage({ api, consoleInfo }: NetworksPageProps) {
  const { t } = useTranslation('networks');
  const networksResource = useResource(() => api.list_networks(), 'central-networks', 5000);
  const gatewayResource = useResource(() => api.get_gateway_info(), 'network-gateway');
  const [searchQuery, setSearchQuery] = useState(readInitialSearchQuery);
  const [isCreateOpen, setIsCreateOpen] = useState(false);
  const [isBusy, setIsBusy] = useState(false);
  const notice = useNotice();

  const filteredNetworks = useMemo(() => {
    const normalizedQuery = searchQuery.trim().toLocaleLowerCase();
    return (networksResource.data ?? [])
      .filter(network =>
        `${network.display_name} ${network.network_name}`
          .toLocaleLowerCase()
          .includes(normalizedQuery),
      )
      .sort((left, right) => left.display_name.localeCompare(right.display_name));
  }, [networksResource.data, searchQuery]);

  if (consoleInfo.webhook_auth) {
    return <Empty title={t('list.externalTitle')} />;
  }

  return (
    <div className="page networks-page">
      {networksResource.error && (
        <Alert tone="error">
          {t('list.readFailed', { error: networksResource.error })}{' '}
          <Button tone="ghost" onClick={networksResource.refresh}>
            {t('actions.retry')}
          </Button>
        </Alert>
      )}

      <Panel
        className="list-panel"
        title={
          networksResource.data === undefined
            ? t('actions.loading')
            : t('list.count', { count: filteredNetworks.length })
        }
        action={
          <div className="list-header-actions">
            <label className="search-field">
              <span className="sr-only">{t('list.search')}</span>
              <input
                aria-label={t('list.search')}
                type="search"
                value={searchQuery}
                onChange={event => setSearchQuery(event.target.value)}
                placeholder={t('list.searchPlaceholder')}
              />
            </label>
            <Button
              icon="refresh"
              tone="ghost"
              busy={networksResource.loading}
              onClick={() => {
                api.clear_snapshots();
                networksResource.refresh();
              }}
            >
              {t('actions.refresh')}
            </Button>
            <Button
              icon="plus"
              onClick={() => setIsCreateOpen(true)}
              disabled={gatewayResource.loading}
            >
              {t('list.create')}
            </Button>
          </div>
        }
      >
        {networksResource.loading && !networksResource.data ? (
          <div className="loading-lines" role="status">
            {t('list.loading')}
          </div>
        ) : networksResource.data?.length === 0 ? (
          <Empty
            title={t('list.emptyTitle')}
            action={
              <Button onClick={() => setIsCreateOpen(true)}>{t('list.create')}</Button>
            }
          />
        ) : filteredNetworks.length === 0 && networksResource.data ? (
          <Empty
            title={t('list.noMatches')}
            action={
              <Button tone="ghost" onClick={() => setSearchQuery('')}>
                {t('actions.clearSearch')}
              </Button>
            }
          />
        ) : (
          <div className="entity-list network-list">
            {filteredNetworks.map(network => (
              <article key={network.network_id} className="entity-row">
                <button
                  className="entity-name"
                  onClick={() => navigate(networkPath(network.network_id))}
                >
                  <span className="entity-symbol" aria-hidden="true">
                    <Icon name="shield" size={20} />
                  </span>
                  <span>
                    <strong>{network.display_name}</strong>
                    <small className="mono">{network.network_name}</small>
                  </span>
                </button>

                <div className="entity-facts">
                  <span>{networkMethodName(network.networking_method)}</span>
                  <span>
                    {t('list.online', {
                      online: network.online_member_count,
                      total: network.member_count,
                    })}
                  </span>
                  <Status
                    state={network.secure_mode ? 'applied' : 'unknown'}
                    label={t(network.secure_mode ? 'modes.secure' : 'modes.standard')}
                  />
                </div>

                <Button
                  tone="ghost"
                  icon="arrow"
                  onClick={() => navigate(networkPath(network.network_id))}
                >
                  {t('list.manage')}
                </Button>
              </article>
            ))}
          </div>
        )}
      </Panel>

      <Dialog
        open={isCreateOpen}
        title={t('list.create')}
        onClose={() => {
          if (!isBusy) {
            setIsCreateOpen(false);
          }
        }}
        wide
      >
        {gatewayResource.error && (
          <Alert tone="warning">
            {t('list.gatewayUnavailable')}
            <Button tone="ghost" onClick={gatewayResource.refresh}>
              {t('actions.reload')}
            </Button>
          </Alert>
        )}
        {isCreateOpen && (
          <NetworkSettingsForm
            gateway={gatewayResource.data}
            busy={isBusy}
            onCancel={() => setIsCreateOpen(false)}
            onSave={async (settings, secret) => {
              setIsBusy(true);
              try {
                const createdNetwork = await api.create_network(settings, secret);
                setIsCreateOpen(false);
                networksResource.refresh();
                notice({ key: 'list.created', ns: 'networks' }, 'success');
                navigate(networkPath(createdNetwork.network_id));
              } finally {
                setIsBusy(false);
              }
            }}
          />
        )}
      </Dialog>
    </div>
  );
}

export default NetworksPage;
