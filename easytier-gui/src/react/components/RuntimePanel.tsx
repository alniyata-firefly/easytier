import { lazy, Suspense, useEffect, useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { latencyMs, lossRate } from '../../../../easytier-web/frontend-lib/src/modules/statusDisplay';
import type { GUIRemoteClient } from '../../native/bridge';
import { runtimeIpv4Label, runtimeNextHopLabel } from '../lib/runtime-routes';
import { NetworkTypes, RuntimeDisplay, Utils } from '../lib/shared';
import { connectionTotal, TrafficHistory, type TrafficPoint } from '../lib/traffic-history';
import { FecStatus } from './FecStatus';
import { TrafficChart } from './TrafficChart';
import { Empty, Tabs } from './ui';

const PortalPanel = lazy(() =>
  import('./PortalPanel').then(module => ({ default: module.PortalPanel })),
);

const RUNTIME_TABS = ['overview', 'connections', 'routes', 'events', 'portal'] as const;

const CONNECTION_COLUMNS = [
  'hostname',
  'virtualIp',
  'direct',
  'protocol',
  'latency',
  'loss',
  'upload',
  'download',
  'version',
] as const;

const ROUTE_COLUMNS = ['hostname', 'virtualIp', 'gateway', 'cost', 'routes'] as const;

function formatNatType(natType: number | string | null | undefined): string {
  if (natType == null) return '—';
  return typeof natType === 'number' ? NetworkTypes.NatType[natType] : natType;
}

export function RuntimePanel({
  id,
  info,
  running,
  client,
  readOnly,
}: {
  id: string;
  info?: NetworkTypes.NetworkInstanceRunningInfo;
  running: boolean;
  client: GUIRemoteClient;
  readOnly: boolean;
}) {
  const { t } = useTranslation('client');
  const [activeTab, setActiveTab] = useState('overview');
  const historyRef = useRef(new TrafficHistory());
  const [points, setPoints] = useState<TrafficPoint[]>([]);
  const [rate, setRate] = useState<{ rx?: number; tx?: number }>({});

  useEffect(() => {
    if (!running || !info) {
      historyRef.current.reset();
      setPoints([]);
      setRate({});
      return;
    }

    const connections = info.peers.flatMap(peer => peer.conns);
    const rxBytes = connectionTotal(connections, 'rx');
    const txBytes = connectionTotal(connections, 'tx');
    // 将当前活跃连接 ID 集合编入采样作用域，连接集变化时避免旧累计值导致速率尖峰
    const connIds = connections.map(conn => conn.conn_id).sort().join(',');
    const scope = `${id}:${connIds}`;
    const now = performance.now();
    const nextPoints = historyRef.current.sample(scope, now, rxBytes, txBytes);
    const latestPoint = nextPoints[nextPoints.length - 1];

    setPoints(nextPoints);
    setRate({
      rx: latestPoint?.rx ?? undefined,
      tx: latestPoint?.tx ?? undefined,
    });
  }, [id, info, running]);

  if (!running) {
    return <Empty title={t('notRunning')} />;
  }
  if (!info) {
    return <Empty title={t('resourceUnavailable')} />;
  }

  const node = info.my_node_info;
  const formatQuantity = (value: unknown) => RuntimeDisplay.formatQuantity(value, true);
  const formatSpeed = (value?: number) =>
    value == null ? '—' : `${formatQuantity(Math.floor(value))}/s`;

  const totalConnections = info.peers.reduce(
    (count, peer) => count + peer.conns.length,
    0,
  );
  const virtualIps = [
    node?.virtual_ipv4 ? runtimeIpv4Label(node.virtual_ipv4) : '',
    node?.virtual_ipv6?.address
      ? `${Utils.ipv6ToString(node.virtual_ipv6.address)}/${node.virtual_ipv6.network_length}`
      : '',
  ]
    .filter(Boolean)
    .join(', ');
  const publicIps = [
    Utils.ipv4ToString(node?.ips?.public_ipv4),
    Utils.ipv6ToString(node?.ips?.public_ipv6),
  ]
    .filter(Boolean)
    .join(', ');
  const udpNat = formatNatType(node?.stun_info?.udp_nat_type);
  const tcpNat = formatNatType(node?.stun_info?.tcp_nat_type);
  const listeners = node?.listeners?.map(item => item.url).join(', ');

  return (
    <div className="form-stack">
      <Tabs
        items={RUNTIME_TABS.map(tabId => ({ id: tabId, label: t(tabId) }))}
        value={activeTab}
        onChange={setActiveTab}
      />

      {activeTab === 'overview' && (
        <>
          <div className="client-metrics">
            <div>
              <span>{t('upload')}</span>
              <strong>{formatSpeed(rate.tx)}</strong>
            </div>
            <div>
              <span>{t('download')}</span>
              <strong>{formatSpeed(rate.rx)}</strong>
            </div>
            <div>
              <span>{t('connections')}</span>
              <strong>{totalConnections}</strong>
            </div>
          </div>

          <TrafficChart points={points} />

          <dl className="detail-list">
            <dt>{t('hostname')}</dt>
            <dd>{node?.hostname || '—'}</dd>
            <dt>{t('version')}</dt>
            <dd>{node?.version || '—'}</dd>
            <dt>{t('peerId')}</dt>
            <dd>{node?.peer_id ?? '—'}</dd>
            <dt>{t('virtualIp')}</dt>
            <dd>{virtualIps || '—'}</dd>
            <dt>{t('device')}</dt>
            <dd>{info.dev_name || '—'}</dd>
            <dt>{t('publicIp')}</dt>
            <dd>{publicIps || '—'}</dd>
            <dt>{t('nat')}</dt>
            <dd>
              UDP {udpNat} / TCP {tcpNat}
            </dd>
            <dt>{t('listeners')}</dt>
            <dd>{listeners || '—'}</dd>
          </dl>
        </>
      )}

      {activeTab === 'connections' && (
        <div className="table-wrap">
          <table className="data-table">
            <thead>
              <tr>
                {CONNECTION_COLUMNS.map(key => (
                  <th key={key}>{t(key)}</th>
                ))}
              </tr>
            </thead>
            <tbody>
              {info.peer_route_pairs.map(pair => {
                const tunnelTypes = pair.peer?.conns
                  ?.map(conn => conn.tunnel?.tunnel_type)
                  .filter(Boolean)
                  .join(', ');
                return (
                  <tr key={pair.route.peer_id}>
                    <td>{pair.route.hostname || String(pair.route.peer_id)}</td>
                    <td>{runtimeIpv4Label(pair.route.ipv4_addr)}</td>
                    <td>{t(pair.peer?.conns?.length ? 'direct' : 'relay')}</td>
                    <td>{tunnelTypes || '—'}</td>
                    <td>{latencyMs(pair) || '—'}</td>
                    <td>{lossRate(pair) || '—'}</td>
                    <td>{formatQuantity(connectionTotal(pair.peer?.conns, 'tx'))}</td>
                    <td>{formatQuantity(connectionTotal(pair.peer?.conns, 'rx'))}</td>
                    <td>{pair.route.version || '—'}</td>
                  </tr>
                );
              })}
            </tbody>
          </table>
        </div>
      )}

      {activeTab === 'connections' && info.peers.length > 0 && (
        <div className="table-wrap">
          <table className="data-table">
            <thead>
              <tr>
                <th>{t('peerId')}</th>
                <th>{t('protocol')}</th>
                <th>{t('endpoint')}</th>
              </tr>
            </thead>
            <tbody>
              {info.peers.flatMap(peer =>
                peer.conns.map(conn => (
                  <tr key={conn.conn_id}>
                    <td>{peer.peer_id}</td>
                    <td>
                      {conn.tunnel?.tunnel_type || '—'}
                      <FecStatus stats={conn.fec} />
                    </td>
                    <td className="endpoint-cell">
                      {conn.tunnel?.local_addr?.url || '—'} → {conn.tunnel?.remote_addr?.url || '—'}
                    </td>
                  </tr>
                )),
              )}
            </tbody>
          </table>
        </div>
      )}

      {activeTab === 'routes' && (
        <div className="table-wrap">
          <table className="data-table">
            <thead>
              <tr>
                {ROUTE_COLUMNS.map(key => (
                  <th key={key}>{t(key)}</th>
                ))}
              </tr>
            </thead>
            <tbody>
              {info.routes.map(route => (
                <tr key={route.peer_id}>
                  <td>{route.hostname || String(route.peer_id)}</td>
                  <td>{runtimeIpv4Label(route.ipv4_addr)}</td>
                  <td>{runtimeNextHopLabel(route, info.routes)}</td>
                  <td>{route.cost}</td>
                  <td>{route.proxy_cidrs.join(', ') || '—'}</td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      )}

      {activeTab === 'events' && (
        <div className="event-list">
          {info.events.length ? (
            info.events.map((event, index) => (
              <pre className="code-block" key={index}>
                {event}
              </pre>
            ))
          ) : (
            <Empty title={t('resourceUnavailable')} />
          )}
        </div>
      )}

      {activeTab === 'portal' && (
        <Suspense fallback={<div className="loading">{t('common:busy')}</div>}>
          <PortalPanel id={id} info={info} client={client} readOnly={readOnly} />
        </Suspense>
      )}
    </div>
  );
}
