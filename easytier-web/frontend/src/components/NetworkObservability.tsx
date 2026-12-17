import { useState } from 'react';
import { useTranslation } from 'react-i18next';
import ApiClient, {
  type CentralNetworkMember,
  type NetworkDeployment,
  type NodePeerConn,
  type NodePeerInfo,
  type NodeRouteInfo,
} from '../lib/api';
import { errorDescriptor, useResource, type ErrorDescriptor } from '../lib/hooks';
import { RuntimeDisplay, Utils } from '../lib/shared';
import { Alert, Button, Empty, Field, Panel, Status } from './ui';
import { FecStatus } from './FecStatus';
import { ManagementStatus } from './ManagementStatus';
import { useMetricFormat } from './MetricFormat';
import { NodeMetrics } from './NodeMetrics';

interface NetworkObservabilityProps {
  api: ApiClient;
  networkId: string;
  members: CentralNetworkMember[];
  gateway?: NetworkDeployment['gateway'];
  managementUnknown?: boolean;
}

interface LocalObservation {
  deviceId: string;
  peers?: NodePeerInfo[];
  routes?: NodeRouteInfo[];
  errors: Array<{ part: string; error: ErrorDescriptor }>;
}

interface PeerConnectionRow {
  peerId: number;
  hostname: string;
  conn: NodePeerConn;
}

const OBSERVATION_ERROR_PARTS = ['connections', 'routes'] as const;

function getMemberDisplayName(member: CentralNetworkMember): string {
  return member.hostname_override || member.alias || member.hostname || member.device_id;
}

function extractEndpointUrl(value: unknown): string {
  if (typeof value === 'string') {
    return value;
  }
  if (value && typeof value === 'object') {
    return String((value as { url?: string }).url ?? '');
  }
  return '';
}

function parseLatencyMs(value: unknown, isMicroseconds = false): number | undefined {
  const count = RuntimeDisplay.counter(value);
  if (count === undefined) {
    return undefined;
  }
  return Number(count) / (isMicroseconds ? 1000 : 1);
}

function formatRouteAddress(route: NodeRouteInfo): string {
  if (route.ipv4_addr?.address) {
    const ip = Utils.ipv4ToString({ addr: route.ipv4_addr.address.addr ?? 0 });
    return `${ip}/${route.ipv4_addr.network_length ?? '?'}`;
  }
  if (route.ipv6_addr?.address) {
    const ip = Utils.ipv6ToString(route.ipv6_addr.address);
    return `${ip}/${route.ipv6_addr.network_length ?? '?'}`;
  }
  return '—';
}

export function NetworkObservability({
  api,
  networkId,
  members,
  gateway,
  managementUnknown = false,
}: NetworkObservabilityProps) {
  const { t } = useTranslation('metrics');
  const metricFormat = useMetricFormat();
  const [selectedDeviceId, setSelectedDeviceId] = useState('');

  const selectedMember =
    members.find(member => member.device_id === selectedDeviceId) ??
    members.find(member => member.online) ??
    members[0];
  const isNodeQueryable = !!selectedMember?.online && selectedMember.running !== false;

  const observationResource = useResource(
    async () => {
      if (!selectedMember || !isNodeQueryable) {
        return undefined;
      }

      const settledRequests = await Promise.allSettled([
        api.get_node_peers(selectedMember.device_id, networkId),
        api.get_node_routes(selectedMember.device_id, networkId),
      ]);

      return {
        deviceId: selectedMember.device_id,
        peers: settledRequests[0].status === 'fulfilled' ? settledRequests[0].value : undefined,
        routes: settledRequests[1].status === 'fulfilled' ? settledRequests[1].value : undefined,
        errors: settledRequests.flatMap((result, index) =>
          result.status === 'rejected'
            ? [{ part: OBSERVATION_ERROR_PARTS[index], error: errorDescriptor(result.reason) }]
            : [],
        ),
      } satisfies LocalObservation;
    },
    `node-observation:${networkId}:${selectedMember?.device_id ?? ''}:${isNodeQueryable}`,
    isNodeQueryable ? 8000 : 0,
  );

  const observation =
    observationResource.data?.deviceId === selectedMember?.device_id
      ? observationResource.data
      : undefined;

  const connections: PeerConnectionRow[] = (observation?.peers ?? []).flatMap(peer =>
    peer.conns.map(conn => {
      const routeHostname = observation?.routes?.find(
        route => route.peer_id === peer.peer_id,
      )?.hostname;
      const fallbackName =
        gateway?.peer_id === peer.peer_id
          ? t('network.gateway')
          : t('network.nodeName', { id: peer.peer_id });

      return {
        peerId: peer.peer_id,
        hostname: routeHostname || fallbackName,
        conn,
      };
    }),
  );

  const formatObservationErrors = (item: LocalObservation): string =>
    item.errors
      .map(failure =>
        t('network.requestFailed', {
          part: t(`network.parts.${failure.part}`),
          error: t(failure.error.key, { ...failure.error.values, ns: failure.error.ns }),
        }),
      )
      .join(t('errorSeparator'));

  const selectedRunningState = managementUnknown
    ? 'unknown'
    : selectedMember?.running === true
      ? 'running'
      : selectedMember?.running === false
        ? 'stopped'
        : 'unknown';

  return (
    <div className="network-observability stack">
      {observationResource.error && (
        <Alert tone="warning">
          {t('network.readFailed', { error: observationResource.error })}
          <Button tone="ghost" onClick={observationResource.refresh}>
            {t('common:retry')}
          </Button>
        </Alert>
      )}

      {selectedMember ? (
        <Panel
          title={t('network.nodeObservation', { name: getMemberDisplayName(selectedMember) })}
          className="node-observation-panel"
          action={
            <div className="actions">
              <Button
                icon="refresh"
                tone="ghost"
                busy={observationResource.loading}
                onClick={observationResource.refresh}
              >
                {t('common:refresh')}
              </Button>
            </div>
          }
        >
          <div className="node-observation-toolbar">
            <Field label={t('network.selectNode')}>
              <select
                aria-label={t('network.selectNode')}
                value={selectedMember.device_id}
                onChange={event => setSelectedDeviceId(event.target.value)}
              >
                {members.map(member => (
                  <option key={member.device_id} value={member.device_id}>
                    {getMemberDisplayName(member)}
                    {member.online || managementUnknown ? '' : t('network.offlineSuffix')}
                  </option>
                ))}
              </select>
            </Field>
            <ManagementStatus online={selectedMember.online} unknown={managementUnknown} />
            <Status state={selectedRunningState} />
          </div>

          {selectedMember.running === false && selectedMember.online ? (
            <Empty title={t('network.stopped')} />
          ) : (
            <>
              <NodeMetrics
                key={`${networkId}:${selectedMember.device_id}`}
                api={api}
                machineId={selectedMember.device_id}
                instanceId={networkId}
                online={selectedMember.online}
                nodeName={getMemberDisplayName(selectedMember)}
              />

              {selectedMember.online && (
                <div className="node-connectivity stack">
                  {!!observation?.errors.length && (
                    <Alert tone="warning">
                      {formatObservationErrors(observation)}
                      <Button tone="ghost" onClick={observationResource.refresh}>
                        {t('network.reread')}
                      </Button>
                    </Alert>
                  )}

                  <details open className="connection-details">
                    <summary>
                      {t('network.connectionCount', { count: connections.length })}
                    </summary>
                    {observation?.peers === undefined ? (
                      <p className="muted">
                        {t(
                          observationResource.loading
                            ? 'network.connectionsLoading'
                            : 'network.connectionsUnavailable',
                        )}
                      </p>
                    ) : connections.length === 0 ? (
                      <p className="muted">{t('network.noConnections')}</p>
                    ) : (
                      <div className="table-wrap">
                        <table className="data-table">
                          <thead>
                            <tr>
                              <th>{t('network.remoteNode')}</th>
                              <th>{t('network.tunnel')}</th>
                              <th>{t('network.remoteAddress')}</th>
                              <th>{t('network.latency')}</th>
                              <th>{t('network.traffic')}</th>
                              <th>{t('network.state')}</th>
                            </tr>
                          </thead>
                          <tbody>
                            {connections.map(({ peerId, hostname, conn }) => {
                              const remoteEndpoint = extractEndpointUrl(conn.tunnel?.remote_addr);
                              const connState = conn.is_closed
                                ? 'stopped'
                                : conn.tunnel
                                  ? 'running'
                                  : 'unknown';
                              const connLabelKey = conn.is_closed
                                ? 'network.closed'
                                : conn.tunnel
                                  ? 'network.active'
                                  : 'unknown';

                              return (
                                <tr key={`${peerId}:${conn.conn_id}`}>
                                  <td>
                                    {hostname}
                                    <div className="muted small">#{peerId}</div>
                                  </td>
                                  <td>
                                    {conn.tunnel?.tunnel_type || t('unknown')}{' '}
                                    {RuntimeDisplay.endpointFamily(remoteEndpoint)}
                                    <FecStatus stats={conn.fec} />
                                  </td>
                                  <td className="mono small">{remoteEndpoint || '—'}</td>
                                  <td className="numeric">
                                    {metricFormat.milliseconds(
                                      parseLatencyMs(conn.stats?.latency_us, true),
                                    )}
                                  </td>
                                  <td className="numeric small">
                                    ↓ {metricFormat.quantity(conn.stats?.rx_bytes, true)}
                                    <br />
                                    ↑ {metricFormat.quantity(conn.stats?.tx_bytes, true)}
                                  </td>
                                  <td>
                                    <Status state={connState} label={t(connLabelKey)} />
                                  </td>
                                </tr>
                              );
                            })}
                          </tbody>
                        </table>
                      </div>
                    )}
                  </details>

                  <details className="route-details">
                    <summary>
                      {t('network.routesCount', {
                        count: observation?.routes?.length,
                        value: observation?.routes?.length ?? t('unknown'),
                      })}
                    </summary>
                    {observation?.routes === undefined ? (
                      <p className="muted">
                        {t(
                          observationResource.loading
                            ? 'network.routesLoading'
                            : 'network.routesUnavailable',
                        )}
                      </p>
                    ) : observation.routes.length === 0 ? (
                      <p className="muted">{t('network.noRoutes')}</p>
                    ) : (
                      <div className="table-wrap">
                        <table className="data-table">
                          <thead>
                            <tr>
                              <th>{t('network.node')}</th>
                              <th>{t('network.virtualAddress')}</th>
                              <th>{t('network.cost')}</th>
                              <th>{t('network.nextHop')}</th>
                              <th>{t('network.pathLatency')}</th>
                              <th>{t('network.proxyNetworks')}</th>
                            </tr>
                          </thead>
                          <tbody>
                            {observation.routes.map(route => {
                              const pathLatencyMs =
                                route.path_latency == null || !Number.isFinite(route.path_latency)
                                  ? undefined
                                  : Number(route.path_latency.toFixed(2));

                              return (
                                <tr key={route.peer_id}>
                                  <td>{route.hostname || `#${route.peer_id}`}</td>
                                  <td className="mono">{formatRouteAddress(route)}</td>
                                  <td>{route.cost ?? '—'}</td>
                                  <td className="mono">
                                    {route.next_hop_peer_id == null
                                      ? '—'
                                      : `#${route.next_hop_peer_id}`}
                                  </td>
                                  <td className="numeric">
                                    {metricFormat.milliseconds(pathLatencyMs)}
                                  </td>
                                  <td className="mono small">
                                    {route.proxy_cidrs?.join(', ') || '—'}
                                  </td>
                                </tr>
                              );
                            })}
                          </tbody>
                        </table>
                      </div>
                    )}
                  </details>
                </div>
              )}
            </>
          )}
        </Panel>
      ) : (
        <Empty title={t('network.noMembers')} />
      )}
    </div>
  );
}

export default NetworkObservability;
