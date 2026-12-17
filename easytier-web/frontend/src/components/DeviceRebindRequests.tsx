import { useRef, useState, type FormEvent } from 'react';
import { AxiosError } from 'axios';
import { useTranslation } from 'react-i18next';
import type ApiClient from '../lib/api';
import type { DeviceRebindRequest } from '../lib/api';
import { errorDescriptor, type ErrorDescriptor } from '../lib/hooks';
import { currentLocale, formatDate } from '../lib/i18n';
import { Alert, Button, Dialog, Empty, Panel, useNotice } from './ui';

type RebindSelection = {
  request: DeviceRebindRequest;
  action: 'approve' | 'reject';
};

function parseDeviceOs(value: string): string {
  try {
    const parsed: unknown = JSON.parse(value);
    if (
      parsed &&
      typeof parsed === 'object' &&
      'os_type' in parsed &&
      typeof parsed.os_type === 'string'
    ) {
      return parsed.os_type;
    }
  } catch {
    // 旧版客户端可能直接上报非 JSON 格式的系统名称
  }
  return value || '—';
}

export function DeviceRebindRequests({
  api,
  requests,
  loading,
  error,
  onRefresh,
  onResolved,
}: {
  api: ApiClient;
  requests?: DeviceRebindRequest[];
  loading: boolean;
  error?: string;
  onRefresh: () => void;
  onResolved: () => void;
}) {
  const { t } = useTranslation('devices');
  const notice = useNotice();
  const [selection, setSelection] = useState<RebindSelection>();
  const [busy, setBusy] = useState(false);
  const [failure, setFailure] = useState<ErrorDescriptor | 'conflict'>();
  const [resolvedIds, setResolvedIds] = useState<Set<string>>(() => new Set());
  const submittingRef = useRef(false);

  const pendingRequests = (requests ?? []).filter(
    request => request.status === 'pending' && !resolvedIds.has(request.id),
  );
  const isSelectionPending =
    selection && pendingRequests.some(request => request.id === selection.request.id);

  const formatOriginalDeviceName = (request: DeviceRebindRequest) =>
    request.old_device_alias ||
    request.old_hostname ||
    request.token_label ||
    t('labels.unnamedDevice');

  const openConfirmDialog = (
    request: DeviceRebindRequest,
    action: RebindSelection['action'],
  ) => {
    setFailure(undefined);
    setSelection({ request, action });
  };

  const closeConfirmDialog = () => {
    if (!submittingRef.current) {
      setSelection(undefined);
    }
  };

  const handleSubmit = async (event: FormEvent) => {
    event.preventDefault();
    if (
      !selection ||
      !isSelectionPending ||
      error ||
      failure === 'conflict' ||
      submittingRef.current
    ) {
      return;
    }

    const { request, action } = selection;
    submittingRef.current = true;
    setBusy(true);
    setFailure(undefined);
    try {
      if (action === 'approve') {
        await api.approve_device_rebind_request(request.id);
      } else {
        await api.reject_device_rebind_request(request.id);
      }
      setResolvedIds(previous => new Set(previous).add(request.id));
      setSelection(undefined);
      notice({
        ns: 'devices',
        key: action === 'approve' ? 'rebind.approved' : 'rebind.rejected',
      });
      onResolved();
    } catch (caughtError) {
      const isConflict =
        caughtError instanceof AxiosError && caughtError.response?.status === 409;
      setFailure(isConflict ? 'conflict' : errorDescriptor(caughtError));
      onRefresh();
    } finally {
      submittingRef.current = false;
      setBusy(false);
    }
  };

  const failureMessage =
    failure === 'conflict'
      ? t('rebind.conflict')
      : failure
        ? t(failure.key, { ns: failure.ns, ...failure.values })
        : '';

  return (
    <>
      <Panel
        title={t('rebind.title')}
        action={
          <Button
            tone="ghost"
            icon="refresh"
            disabled={loading || busy}
            onClick={onRefresh}
          >
            {t('actions.refresh')}
          </Button>
        }
      >
        {error ? <Alert tone="error">{error}</Alert> : null}

        {requests === undefined && loading ? (
          <div className="loading" role="status">
            {t('rebind.loading')}
          </div>
        ) : pendingRequests.length ? (
          <div className="table-wrap">
            <table className="data-table">
              <thead>
                <tr>
                  <th>{t('rebind.originalDevice')}</th>
                  <th>{t('rebind.newIdentity')}</th>
                  <th>{t('rebind.client')}</th>
                  <th>{t('rebind.discovered')}</th>
                  <th>{t('labels.actions')}</th>
                </tr>
              </thead>
              <tbody>
                {pendingRequests.map(request => (
                  <tr key={request.id}>
                    <td>
                      <span className="entity-name">
                        {formatOriginalDeviceName(request)}
                      </span>
                      <div className="entity-secondary mono">
                        {request.old_machine_id}
                      </div>
                      <div className="entity-secondary">
                        {t('rebind.tokenLabel', {
                          label: request.token_label || '—',
                        })}
                      </div>
                    </td>
                    <td>
                      <span className="entity-name">
                        {request.hostname || t('labels.unnamedDevice')}
                      </span>
                      <div className="entity-secondary mono">
                        {request.new_machine_id}
                      </div>
                    </td>
                    <td>
                      {parseDeviceOs(request.device_os)}
                      <div className="entity-secondary">
                        {request.easytier_version || '—'}
                      </div>
                    </td>
                    <td>
                      {formatDate(request.created_at)}
                      <div className="entity-secondary">
                        {t('rebind.attemptCount', {
                          count: request.attempt_count,
                          countFormatted: request.attempt_count.toLocaleString(
                            currentLocale(),
                          ),
                        })}
                      </div>
                    </td>
                    <td>
                      <div className="actions">
                        <Button
                          disabled={busy || !!error}
                          onClick={() => openConfirmDialog(request, 'approve')}
                        >
                          {t('rebind.approve')}
                        </Button>
                        <Button
                          tone="danger"
                          disabled={busy || !!error}
                          onClick={() => openConfirmDialog(request, 'reject')}
                        >
                          {t('rebind.reject')}
                        </Button>
                      </div>
                    </td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        ) : !error ? (
          <Empty title={t('rebind.none')} />
        ) : null}
      </Panel>

      <Dialog
        open={!!selection}
        title={t(
          selection?.action === 'reject'
            ? 'rebind.rejectTitle'
            : 'rebind.approveTitle',
        )}
        onClose={closeConfirmDialog}
      >
        {selection ? (
          <form className="form-stack" onSubmit={handleSubmit}>
            {failureMessage ? (
              <Alert tone="error">{failureMessage}</Alert>
            ) : !isSelectionPending ? (
              <Alert tone="warning">{t('rebind.noLongerPending')}</Alert>
            ) : null}

            <p>
              {t(
                selection.action === 'approve'
                  ? 'rebind.approvePrompt'
                  : 'rebind.rejectPrompt',
                { name: formatOriginalDeviceName(selection.request) },
              )}
            </p>

            <dl className="detail-list">
              <dt>{t('rebind.oldId')}</dt>
              <dd className="mono">{selection.request.old_machine_id}</dd>
              <dt>{t('rebind.newId')}</dt>
              <dd className="mono">{selection.request.new_machine_id}</dd>
              <dt>{t('labels.hostname')}</dt>
              <dd>{selection.request.hostname || '—'}</dd>
              <dt>{t('rebind.token')}</dt>
              <dd>{selection.request.token_label || '—'}</dd>
              <dt>{t('rebind.lastSeen')}</dt>
              <dd>{formatDate(selection.request.last_seen_at)}</dd>
            </dl>

            <div className="actions end">
              <Button tone="ghost" disabled={busy} onClick={closeConfirmDialog}>
                {t('actions.cancel')}
              </Button>
              <Button
                type="submit"
                tone={selection.action === 'reject' ? 'danger' : 'primary'}
                busy={busy}
                disabled={!isSelectionPending || !!error || failure === 'conflict'}
              >
                {t(
                  selection.action === 'reject'
                    ? 'rebind.confirmReject'
                    : 'rebind.confirmApprove',
                )}
              </Button>
            </div>
          </form>
        ) : null}
      </Dialog>
    </>
  );
}
