import { useEffect, useMemo, useState } from 'react';
import { useTranslation } from 'react-i18next';
import ApiClient, {
  type CentralNetworkDetail,
  type CentralNetworkMember,
  type TemporaryPeer,
} from '../lib/api';
import { useResource } from '../lib/hooks';
import { Utils } from '../lib/shared';
import { Alert, Button, Dialog, Empty, Field, Panel, Status, useNotice } from './ui';
import { errorMessage, NetworkValidationError } from './NetworkSettingsForm';
import { ManagementStatus } from './ManagementStatus';
import { managementConnectionState } from '../lib/management-status';
import { MemberEditor, memberName } from './MemberEditor';
import { CustomLifetimeFields } from './CustomLifetimeFields';
import { MAX_JOIN_CREDENTIAL_SECONDS, resolveLifetime } from '../lib/lifetime';
import { supportsUplinkSelectionForOs } from '../../../frontend-lib/src/modules/uplinkCapabilities';

interface NetworkMembersProps {
  api: ApiClient;
  network: CentralNetworkDetail;
  members: CentralNetworkMember[];
  temporaryPeers: TemporaryPeer[];
  loading: boolean;
  managementUnknown?: boolean;
  onChanged: () => void;
  onObserve: () => void;
}

export function NetworkMembers({
  api,
  network,
  members,
  temporaryPeers,
  loading,
  managementUnknown = false,
  onChanged,
  onObserve,
}: NetworkMembersProps) {
  const { t } = useTranslation('networks');
  const [searchQuery, setSearchQuery] = useState('');
  const [isAddDialogOpen, setIsAddDialogOpen] = useState(false);
  const [editingMember, setEditingMember] = useState<CentralNetworkMember | null>(null);
  const [removingMember, setRemovingMember] = useState<CentralNetworkMember | null>(null);
  const [selectedDeviceIds, setSelectedDeviceIds] = useState<string[]>([]);
  const [isTemporaryMember, setIsTemporaryMember] = useState(false);
  const [ttlOption, setTtlOption] = useState('604800');
  const [customTtlDays, setCustomTtlDays] = useState('7');
  const [isBusy, setIsBusy] = useState(false);
  const [actionError, setActionError] = useState<unknown>(null);
  const notice = useNotice();

  const devicesResource = useResource(
    () => api.list_machines(),
    `member-candidates:${network.network_id}`,
    isAddDialogOpen ? 5000 : 0,
  );

  const deviceInfos = useMemo(
    () => (devicesResource.data ?? []).map(Utils.buildDeviceInfo),
    [devicesResource.data],
  );

  const candidateDevices = useMemo(
    () =>
      deviceInfos
        .filter(
          device =>
            !!device.machine_id &&
            !members.some(member => member.device_id === device.machine_id),
        )
        .sort(
          (left, right) =>
            Number(right.online) - Number(left.online) ||
            (left.alias || left.hostname || '').localeCompare(
              right.alias || right.hostname || '',
            ),
        ),
    [deviceInfos, members],
  );

  const supportsUplinkSelection = supportsUplinkSelectionForOs(
    deviceInfos.find(device => device.machine_id === editingMember?.device_id)?.device_os?.os_type,
  );

  const filteredMembers = useMemo(() => {
    const normalizedQuery = searchQuery.trim().toLocaleLowerCase();
    return members
      .filter(member => {
        const address =
          member.runtime_virtual_ipv4 ?? member.virtual_ipv4 ?? member.allocated_ipv4 ?? '';
        const searchable = `${memberName(member)} ${member.device_id} ${address}`;
        return searchable.toLocaleLowerCase().includes(normalizedQuery);
      })
      .sort(
        (left, right) =>
          Number(right.online) - Number(left.online) ||
          memberName(left).localeCompare(memberName(right)),
      );
  }, [members, searchQuery]);

  const externalPeers = temporaryPeers.filter(
    peer =>
      !members.some(member => member.credential_id && member.credential_id === peer.credential_id),
  );

  useEffect(() => {
    setIsAddDialogOpen(false);
    setEditingMember(null);
    setRemovingMember(null);
    setSearchQuery('');
  }, [network.network_id]);

  const handleOpenAddDialog = () => {
    setActionError(null);
    setSelectedDeviceIds([]);
    setIsTemporaryMember(network.secure_mode === true);
    setTtlOption('604800');
    setCustomTtlDays('7');
    setIsAddDialogOpen(true);
    api.clear_snapshots();
    devicesResource.refresh();
  };

  const handleAddMembers = async () => {
    if (!selectedDeviceIds.length || isBusy) {
      return;
    }

    setActionError(null);
    const lifetime = isTemporaryMember
      ? resolveLifetime(ttlOption, customTtlDays, MAX_JOIN_CREDENTIAL_SECONDS)
      : { valid: true as const, seconds: undefined };
    if (!lifetime.valid) {
      setActionError(new NetworkValidationError('members.invalidTtl'));
      return;
    }

    setIsBusy(true);
    try {
      await api.add_network_members(
        network.network_id,
        selectedDeviceIds,
        isTemporaryMember,
        lifetime.seconds,
      );
      setIsAddDialogOpen(false);
      notice({ key: 'members.added', ns: 'networks' }, 'success');
      onChanged();
    } catch (failure) {
      setActionError(failure);
    } finally {
      setIsBusy(false);
    }
  };

  const handleRemoveMember = async () => {
    if (!removingMember) {
      return;
    }

    setIsBusy(true);
    setActionError(null);
    try {
      await api.remove_network_member(network.network_id, removingMember.device_id);
      setRemovingMember(null);
      notice({ key: 'members.removed', ns: 'networks' }, 'success');
      onChanged();
    } catch (failure) {
      setActionError(failure);
    } finally {
      setIsBusy(false);
    }
  };

  const onlineMemberCount = managementUnknown
    ? '—'
    : members.filter(member => member.online).length;

  return (
    <>
      <Panel
        title={t('members.title')}
        action={
          <Button icon="plus" onClick={handleOpenAddDialog}>
            {t('members.add')}
          </Button>
        }
      >
        <div className="list-toolbar">
          <label className="search-field">
            <span className="sr-only">{t('members.search')}</span>
            <input
              aria-label={t('members.search')}
              type="search"
              placeholder={t('members.searchPlaceholder')}
              value={searchQuery}
              onChange={event => setSearchQuery(event.target.value)}
            />
          </label>
          <span className="muted">
            {t('list.online', { online: onlineMemberCount, total: members.length })}
          </span>
          <Button tone="ghost" busy={loading} icon="refresh" onClick={onChanged}>
            {t('actions.refresh')}
          </Button>
        </div>

        {members.length === 0 ? (
          <Empty
            title={t('members.emptyTitle')}
            action={<Button onClick={handleOpenAddDialog}>{t('members.add')}</Button>}
          />
        ) : filteredMembers.length === 0 ? (
          <Empty
            title={t('members.noMatches')}
            action={
              <Button tone="ghost" onClick={() => setSearchQuery('')}>
                {t('actions.clearSearch')}
              </Button>
            }
          />
        ) : (
          <div className="entity-list member-list">
            {filteredMembers.map(member => {
              const displayAddress =
                member.runtime_virtual_ipv4 ||
                member.virtual_ipv4 ||
                member.allocated_ipv4 ||
                t('members.addressPending');
              const versionSuffix = member.version ? ` · v${member.version.split('-')[0]}` : '';
              const connectionState = managementConnectionState(
                member.online,
                managementUnknown,
              );
              const runningStatusKey =
                !managementUnknown && member.running === true
                  ? 'members.running'
                  : !managementUnknown && member.running === false
                    ? 'members.stopped'
                    : 'members.runningUnknown';

              return (
                <article className="entity-row member-row" key={member.member_id}>
                  <div className="entity-name">
                    <span
                      className={`connection-dot ${!managementUnknown && member.online ? 'online' : ''}`}
                      aria-hidden="true"
                    />
                    <span>
                      <strong>{memberName(member)}</strong>
                      <small className="mono">
                        {displayAddress}
                        {versionSuffix}
                      </small>
                      <small>
                        {t(`common:managementStatus.${connectionState}`)}
                        {' · '}
                        {t(runningStatusKey)}
                        {member.temporary ? ` · ${t('members.credentialMember')}` : ''}
                      </small>
                    </span>
                  </div>

                  <div className="deployment-fact">
                    <Status
                      state={managementUnknown ? 'unknown' : member.deployment?.state ?? 'unknown'}
                    />
                    {member.deployment?.last_error && (
                      <small className="error-text">{member.deployment.last_error}</small>
                    )}
                    {member.error_msg && <small className="error-text">{member.error_msg}</small>}
                    {member.online && member.runtime_query_error && (
                      <small className="muted" role="status">
                        {t(
                          member.runtime_query_error === 'timeout'
                            ? 'members.runtimeQueryTimeout'
                            : 'members.runtimeQueryUnavailable',
                        )}
                      </small>
                    )}
                  </div>

                  <div className="row-actions">
                    <Button tone="ghost" onClick={() => setEditingMember(member)}>
                      {t('members.configure')}
                    </Button>
                    <Button tone="ghost" onClick={onObserve} disabled={!member.online}>
                      {t('members.observe')}
                    </Button>
                    <Button
                      tone="danger"
                      onClick={() => {
                        setActionError(null);
                        setRemovingMember(member);
                      }}
                    >
                      {t('members.remove')}
                    </Button>
                  </div>
                </article>
              );
            })}
          </div>
        )}
      </Panel>

      {externalPeers.length > 0 && (
        <Panel title={t('members.temporaryTitle')}>
          <div className="entity-list">
            {externalPeers.map(peer => (
              <article className="entity-row" key={peer.peer_id}>
                <div className="entity-name">
                  <span>
                    <strong>{peer.hostname || t('members.peerName', { id: peer.peer_id })}</strong>
                    <small className="mono">{peer.ipv4 || t('members.addressUnknown')}</small>
                  </span>
                </div>
                <span className="mono">{peer.credential_id || t('members.credentialRemoved')}</span>
                <Status state="online" label={t('members.connected')} />
              </article>
            ))}
          </div>
        </Panel>
      )}

      <Dialog
        open={isAddDialogOpen}
        title={t('members.addTitle')}
        onClose={() => {
          if (!isBusy) {
            setIsAddDialogOpen(false);
          }
        }}
        wide
        footer={
          <>
            <Button
              tone="ghost"
              onClick={() => setIsAddDialogOpen(false)}
              disabled={isBusy}
            >
              {t('actions.cancel')}
            </Button>
            <Button
              busy={isBusy}
              disabled={!selectedDeviceIds.length || devicesResource.loading}
              onClick={handleAddMembers}
            >
              {t('members.joinDevices', { count: selectedDeviceIds.length })}
            </Button>
          </>
        }
      >
        {actionError !== null && <Alert tone="error">{errorMessage(actionError)}</Alert>}
        {devicesResource.error && (
          <Alert tone="error">
            {t('members.devicesReadFailed', { error: devicesResource.error })}
            <Button tone="ghost" onClick={devicesResource.refresh}>
              {t('actions.retry')}
            </Button>
          </Alert>
        )}

        {devicesResource.loading && !devicesResource.data ? (
          <p role="status">{t('members.candidatesLoading')}</p>
        ) : candidateDevices.length === 0 ? (
          <Empty
            title={t('members.noCandidates')}
            action={
              <Button tone="ghost" onClick={devicesResource.refresh}>
                {t('actions.reload')}
              </Button>
            }
          />
        ) : (
          <div className="selection-list">
            {candidateDevices.map(device => (
              <label className="selection-row" key={device.machine_id}>
                <input
                  type="checkbox"
                  checked={selectedDeviceIds.includes(device.machine_id)}
                  disabled={isBusy}
                  onChange={event =>
                    setSelectedDeviceIds(previous =>
                      event.target.checked
                        ? [...previous, device.machine_id]
                        : previous.filter(id => id !== device.machine_id),
                    )
                  }
                />
                <span>
                  <strong>{device.alias || device.hostname || device.machine_id}</strong>
                  <small className="mono">{device.machine_id}</small>
                </span>
                <ManagementStatus online={device.online} unknown={!!devicesResource.error} />
              </label>
            ))}
          </div>
        )}

        {network.secure_mode && (
          <>
            <Field label={t('members.identity')}>
              <select
                aria-label={t('members.identity')}
                value={isTemporaryMember ? 'credential' : 'trusted'}
                onChange={event => setIsTemporaryMember(event.target.value === 'credential')}
                disabled={isBusy}
              >
                <option value="credential">{t('members.credentialIdentity')}</option>
                <option value="trusted">{t('members.trustedIdentity')}</option>
              </select>
            </Field>

            {isTemporaryMember && (
              <>
                <Field label={t('members.ttl')}>
                  <select
                    aria-label={t('members.ttl')}
                    value={ttlOption}
                    onChange={event => setTtlOption(event.target.value)}
                    disabled={isBusy}
                  >
                    <option value="86400">{t('durations.days1')}</option>
                    <option value="604800">{t('durations.days7')}</option>
                    <option value="2592000">{t('durations.days30')}</option>
                    <option value="custom">{t('common:duration.custom')}</option>
                  </select>
                </Field>
                {ttlOption === 'custom' && (
                  <CustomLifetimeFields
                    value={customTtlDays}
                    maxDays={MAX_JOIN_CREDENTIAL_SECONDS / 86400}
                    disabled={isBusy}
                    onValueChange={setCustomTtlDays}
                  />
                )}
              </>
            )}
          </>
        )}
      </Dialog>

      <Dialog
        open={!!removingMember}
        title={t('members.removeTitle')}
        onClose={() => {
          if (!isBusy) {
            setRemovingMember(null);
          }
        }}
        footer={
          <>
            <Button tone="ghost" onClick={() => setRemovingMember(null)} disabled={isBusy}>
              {t('actions.cancel')}
            </Button>
            <Button tone="danger" busy={isBusy} onClick={handleRemoveMember}>
              {t('members.removeConfirm')}
            </Button>
          </>
        }
      >
        {actionError !== null && <Alert tone="error">{errorMessage(actionError)}</Alert>}
        <p>
          {t('members.removePrompt', {
            member: removingMember ? memberName(removingMember) : '',
            network: network.display_name,
          })}
        </p>
        {removingMember?.temporary && (
          <Alert tone="warning">{t('members.removeCredentialWarning')}</Alert>
        )}
      </Dialog>

      <MemberEditor
        api={api}
        network={network}
        member={editingMember}
        supportsUplinkSelection={supportsUplinkSelection}
        onClose={() => setEditingMember(null)}
        onSaved={onChanged}
      />
    </>
  );
}
