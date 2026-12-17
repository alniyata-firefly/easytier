import { useEffect, useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import ApiClient from '../lib/api';
import { errorDescriptor, type ErrorDescriptor } from '../lib/hooks';
import type { ServerResourcesSnapshot } from '../lib/api';
import { ObservabilityDisplay } from '../lib/shared';
import { useMetricFormat } from './MetricFormat';
import { Alert, Button, Panel } from './ui';

type ServerClock = { unixMs: number; receivedAt: number };
function useSampleClock(serverClock?: ServerClock) {
    const [elapsed, setElapsed] = useState(() => performance.now());
    useEffect(() => {
        const update = () => { if (!document.hidden) setElapsed(performance.now()); };
        const clock = setInterval(update, 1000); document.addEventListener('visibilitychange', update);
        return () => { clearInterval(clock); document.removeEventListener('visibilitychange', update); };
    }, []);
    return serverClock
        ? serverClock.unixMs + Math.max(0, Math.max(elapsed, performance.now()) - serverClock.receivedAt)
        : Date.now();
}
export function HostResources({ resources, supported, loading = false, error, processLabel, serverClock, retainLastSample = false }: {
    resources?: ObservabilityDisplay.HostResources; supported?: boolean; loading?: boolean; error?: string; processLabel?: string; serverClock?: ServerClock; retainLastSample?: boolean;
}) {
    const { t } = useTranslation('metrics'), metricFormat = useMetricFormat(), now = useSampleClock(serverClock);
    const memoryLabel = processLabel ?? t('resources.coreMemory');
    const stale = !!resources && ObservabilityDisplay.staleSample(resources.sampled_at_unix_ms, now, 15000);
    const disksStale = !!resources?.disks?.length && ObservabilityDisplay.staleSample(resources.disks_sampled_at_unix_ms, now, 90000);
    const unknown = (component: string, expired = stale) => (!retainLastSample && expired) || resources?.collection_errors?.includes(component);
    const cpu = unknown('cpu') ? undefined : ObservabilityDisplay.percentage(resources?.cpu_usage_percent);
    const memory = unknown('memory') ? undefined : ObservabilityDisplay.usedMemory(resources?.memory_total_bytes, resources?.memory_available_bytes);
    const rss = unknown('process_rss') ? undefined : resources?.process_rss_bytes;
    const loadTone = (pct?: number) => pct === undefined ? undefined : pct >= 90 ? 'danger' : pct >= 75 ? 'warning' : 'normal';
    const labels: Record<string, string> = { cpu: t('resources.cpu'), memory: t('resources.memory'), process_rss: memoryLabel, disks: t('resources.disks') };
    return <div className="host-resources" data-testid="host-resources" data-stale={stale || disksStale || undefined} aria-busy={loading}>
        {error && (!resources || (!retainLastSample && stale)) && <Alert tone="warning">{t('resources.readFailed', { error })}</Alert>}
        {!loading && !resources && !error && <Alert tone="info">{t(supported === false ? 'resources.unsupported' : supported === true ? 'resources.unavailable' : 'resources.unreported')}</Alert>}
        <dl className="resource-values">
            <div className="resource-value" data-testid="host-cpu"><dt>{t('resources.cpuUsage')}</dt><dd>{metricFormat.percent(cpu)}</dd><progress data-tone={loadTone(cpu)} aria-label={t('resources.cpuUsage')} max={100} value={cpu ?? 0} aria-valuetext={cpu === undefined ? t('unknown') : metricFormat.percent(cpu)} /></div>
            <div className="resource-value" data-testid="host-memory"><dt>{t('resources.hostMemory')}</dt><dd>{metricFormat.quantity(memory?.used, true)}</dd><small className="muted">{t('resources.total', { value: metricFormat.quantity(unknown('memory') ? undefined : resources?.memory_total_bytes, true) })}</small><progress data-tone={loadTone(memory?.percent)} aria-label={t('resources.memoryUsage')} max={100} value={memory?.percent ?? 0} aria-valuetext={memory ? metricFormat.percent(memory.percent) : t('unknown')} /></div>
            <div className="resource-value" data-testid="host-rss"><dt>{memoryLabel}</dt><dd>{metricFormat.quantity(rss, true)}</dd></div>
        </dl>
        {loading && !resources && <p role="status" className="muted small">{t('resources.loading')}</p>}
        {!!resources?.collection_errors?.length && <p className="error-text small">{t('resources.collectionFailed', { components: resources.collection_errors.map(key => labels[key] ?? key).join(t('listSeparator')) })}</p>}
        {!!resources?.disks?.length && <div className="resource-disks" data-testid="host-disks"><div className="resource-subheading"><h3>{t('resources.disks')}</h3></div>{resources.disks.map(disk => {
            const used = unknown('disks', disksStale) ? undefined : ObservabilityDisplay.usedMemory(disk.total_bytes, disk.available_bytes);
            return <div className="disk-resource-row" key={disk.mount_point}><span className="mono">{disk.mount_point}</span><span className="numeric">{t('resources.usedOfTotal', { used: metricFormat.quantity(used?.used, true), total: metricFormat.quantity(unknown('disks', disksStale) ? undefined : disk.total_bytes, true) })}</span><span>{metricFormat.percent(used?.percent)}</span><progress data-tone={loadTone(used?.percent)} aria-label={t('resources.diskUsage', { mount: disk.mount_point })} max={100} value={used?.percent ?? 0} aria-valuetext={used ? metricFormat.percent(used.percent) : t('unknown')} /></div>;
        })}</div>}
    </div>;
}

export function ServerResources({ api }: { api: ApiClient }) {
    const { t } = useTranslation('metrics');
    const [data, setData] = useState<ServerResourcesSnapshot & { clock?: ServerClock }>(), [error, setError] = useState<ErrorDescriptor>(), [loading, setLoading] = useState(true), [hidden, setHidden] = useState(false);
    const refreshRef = useRef<() => void>(() => {});
    useEffect(() => {
        let active = true, busy = false, forbidden = false;
        let stream: EventSource | undefined;
        let lastEventAt = performance.now();
        setData(undefined); setError(undefined); setHidden(false); setLoading(true);
        const hide = () => { forbidden = true; if (active) { stream?.close(); setHidden(true); } };
        const accept = (snapshot: ServerResourcesSnapshot) => {
            if (!active) return;
            lastEventAt = performance.now();
            const serverTime = ObservabilityDisplay.sampleTimestamp(snapshot.server_time_unix_ms);
            setData({ ...snapshot, clock: serverTime === undefined ? undefined : { unixMs: serverTime, receivedAt: performance.now() } });
            setError(undefined); setLoading(false);
        };
        const refresh = async () => {
            if (!active || busy) return;
            busy = true; setLoading(true);
            try { accept(await api.get_server_resources()); }
            catch (failure) {
                if (active) {
                    if ((failure as { response?: { status?: number } })?.response?.status === 403) hide();
                    else setError(errorDescriptor(failure));
                }
            } finally { busy = false; if (active) setLoading(false); }
        };
        refreshRef.current = () => { void refresh(); };
        const networkError = () => { if (active) setError({ key: 'errors.network', ns: 'common' }); };
        const connect = () => {
            if (!active || forbidden) return;
            stream?.close();
            lastEventAt = performance.now();
            stream = api.subscribe_server_resources(accept, networkError, hide);
        };
        void refresh().then(connect);
        const onVisibility = () => {
            if (!active || forbidden) return;
            if (document.hidden) { stream?.close(); stream = undefined; }
            else void refresh().then(connect);
        };
        document.addEventListener('visibilitychange', onVisibility);
        const watchdog = setInterval(() => {
            if (active && !forbidden && !document.hidden && stream && performance.now() - lastEventAt >= 20000) {
                networkError(); connect();
            }
        }, 5000);
        return () => { active = false; document.removeEventListener('visibilitychange', onVisibility); clearInterval(watchdog); stream?.close(); refreshRef.current = () => {}; };
    }, [api]);
    if (hidden) return null;
    return <Panel title={t('resources.serverTitle')} className="server-resources" action={<Button tone="ghost" icon="refresh" busy={loading} onClick={() => refreshRef.current()}>{t('common:refresh')}</Button>}>
        <HostResources resources={data?.host_resources} supported={data?.host_resources_supported} loading={loading} error={error ? t(error.key, { ns: error.ns, ...error.values }) : undefined} processLabel={t('resources.webMemory')} serverClock={data?.clock} retainLastSample />
    </Panel>;
}

export default HostResources;
