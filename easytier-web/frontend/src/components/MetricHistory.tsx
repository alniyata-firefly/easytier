import { useMemo, useState, type FormEvent } from 'react';
import { useTranslation } from 'react-i18next';
import ApiClient from '../lib/api';
import { useResource } from '../lib/hooks';
import { ObservabilityDisplay } from '../lib/shared';
import { Alert, Button, Field } from './ui';
import { MetricChart } from './MetricChart';

interface MetricHistoryProps {
  api: ApiClient;
  machineId: string;
  instanceId: string;
}

interface CustomTimeRange {
  start: number;
  end: number;
}

const METRIC_GROUPS = [
  {
    id: 'traffic',
    labelKey: 'history.groups.traffic',
    metrics: ['traffic_rx_rate', 'traffic_tx_rate'],
  },
  {
    id: 'cpu',
    labelKey: 'history.groups.cpu',
    metrics: ['host_cpu_percent'],
  },
  {
    id: 'memory',
    labelKey: 'history.groups.memory',
    metrics: ['host_memory_used_bytes', 'host_process_rss_bytes'],
  },
  {
    id: 'disks',
    labelKey: 'history.groups.disks',
    metrics: ['host_disk_used_bytes'],
  },
  {
    id: 'rpc',
    labelKey: 'history.groups.rpc',
    metrics: ['rpc_error_rate'],
  },
];

const METRIC_NAME_KEYS: Record<string, string> = {
  traffic_rx_rate: 'metricNames.traffic_rx_rate',
  traffic_tx_rate: 'metricNames.traffic_tx_rate',
  host_cpu_percent: 'metricNames.host_cpu_percent',
  host_memory_used_bytes: 'metricNames.host_memory_used_bytes',
  host_process_rss_bytes: 'metricNames.host_process_rss_bytes',
  host_disk_used_bytes: 'metricNames.host_disk_used_bytes',
  rpc_error_rate: 'metricNames.rpc_error_rate',
};

const PRESET_RANGES = [
  { value: 3600, labelKey: 'history.ranges.hour' },
  { value: 21600, labelKey: 'history.ranges.sixHours' },
  { value: 86400, labelKey: 'history.ranges.day' },
  { value: 604800, labelKey: 'history.ranges.week' },
  { value: 2592000, labelKey: 'history.ranges.month' },
];

const DEFAULT_MAX_RANGE_SECONDS = 2678400;

// 将时间戳格式化为 datetime-local 输入所需的本地时间字符串
function formatLocalDateTime(timestampMs: number): string {
  const date = new Date(timestampMs);
  return new Date(timestampMs - date.getTimezoneOffset() * 60000).toISOString().slice(0, 16);
}

export function MetricHistory({ api, machineId, instanceId }: MetricHistoryProps) {
  const { t } = useTranslation('metrics');
  const capability = useResource(
    () => api.get_observability_capabilities(),
    'history-capabilities',
    60000,
  );
  const [selectedGroupId, setSelectedGroupId] = useState('traffic');
  const [rangeSeconds, setRangeSeconds] = useState(3600);
  const [customRange, setCustomRange] = useState<CustomTimeRange>();
  const [fromInput, setFromInput] = useState(() => formatLocalDateTime(Date.now() - 3600000));
  const [toInput, setToInput] = useState(() => formatLocalDateTime(Date.now()));
  const [validationKey, setValidationKey] = useState<string>();

  const historyAvailable = capability.data?.history_available === true;
  const activeGroup =
    METRIC_GROUPS.find(item => item.id === selectedGroupId) ?? METRIC_GROUPS[0];
  const metricIds = activeGroup.metrics.filter(id =>
    capability.data?.metrics.some(metric => metric.id === id),
  );

  const metricIdList = metricIds.join(',');
  const historyKey =
    `history:${machineId}:${instanceId}:${historyAvailable}:` +
    `${metricIdList}:${rangeSeconds}:${customRange?.start}:${customRange?.end}`;

  const history = useResource(
    async () => {
      if (
        !historyAvailable ||
        !capability.data ||
        !metricIds.length ||
        (rangeSeconds === -1 && !customRange)
      ) {
        return undefined;
      }

      const end = rangeSeconds === -1 ? customRange!.end : Math.floor(Date.now() / 1000);
      const start =
        rangeSeconds === -1
          ? customRange!.start
          : end - Math.min(rangeSeconds, capability.data.max_range_seconds);
      const step = ObservabilityDisplay.historyStep(
        end - start,
        capability.data.min_step_seconds,
        capability.data.max_points_per_series,
      );

      const settledResults = await Promise.allSettled(
        metricIds.map(metric =>
          api.get_node_metrics_history(machineId, instanceId, metric, start, end, step),
        ),
      );

      return {
        start,
        end,
        step,
        results: settledResults.flatMap(result =>
          result.status === 'fulfilled' && result.value.available ? [result.value] : [],
        ),
        errors: settledResults.flatMap((result, index) =>
          result.status === 'rejected' ? [metricIds[index]] : [],
        ),
      };
    },
    historyKey,
    historyAvailable ? 60000 : 0,
  );

  const chartSeries = useMemo(
    () =>
      (history.data?.results ?? []).flatMap(result =>
        result.series.map(row => {
          const metricLabel = METRIC_NAME_KEYS[result.metric]
            ? t(METRIC_NAME_KEYS[result.metric])
            : result.metric;
          const mountSuffix = row.labels.mount_point ? ` (${row.labels.mount_point})` : '';
          return {
            name: `${metricLabel}${mountSuffix}`,
            values: ObservabilityDisplay.historyPoints(row.values, result.step),
          };
        }),
      ),
    [history.data, t],
  );

  const handleApplyRange = (event: FormEvent) => {
    event.preventDefault();
    const start = Math.floor(new Date(fromInput).getTime() / 1000);
    const end = Math.floor(new Date(toInput).getTime() / 1000);
    const maxRangeSeconds = capability.data?.max_range_seconds ?? DEFAULT_MAX_RANGE_SECONDS;

    if (
      !Number.isFinite(start) ||
      !Number.isFinite(end) ||
      start >= end ||
      end > Date.now() / 1000 ||
      end - start > maxRangeSeconds
    ) {
      setValidationKey('history.invalidRange');
      return;
    }

    setValidationKey(undefined);
    setCustomRange({ start, end });
  };

  const availableGroups = METRIC_GROUPS.filter(item =>
    item.metrics.some(id => capability.data?.metrics.some(metric => metric.id === id)),
  );
  const availableRanges = PRESET_RANGES.filter(
    item => item.value <= (capability.data?.max_range_seconds ?? 0),
  );

  return (
    <section
      className="metric-history"
      data-testid="metrics-history"
      aria-label={t('history.title')}
      aria-busy={history.loading || capability.loading}
    >
      <div className="resource-subheading">
        <h3>{t('history.title')}</h3>
        <Button
          tone="ghost"
          icon="refresh"
          busy={capability.loading || history.loading}
          onClick={() => {
            capability.refresh();
            history.refresh();
          }}
        >
          {t('common:refresh')}
        </Button>
      </div>

      {capability.error ? (
        <Alert tone="warning">
          {t('history.capabilityFailed', { error: capability.error })}
          <Button tone="ghost" onClick={capability.refresh}>
            {t('common:retry')}
          </Button>
        </Alert>
      ) : capability.loading && !capability.data ? (
        <p role="status" className="muted">
          {t('history.capabilityLoading')}
        </p>
      ) : !historyAvailable ? (
        <Alert tone="info">{t('history.disabled')}</Alert>
      ) : (
        <>
          <div className="history-controls">
            <Field label={t('history.type')}>
              <select
                aria-label={t('history.type')}
                value={selectedGroupId}
                onChange={event => setSelectedGroupId(event.target.value)}
              >
                {availableGroups.map(item => (
                  <option key={item.id} value={item.id}>
                    {t(item.labelKey)}
                  </option>
                ))}
              </select>
            </Field>

            <Field label={t('history.range')}>
              <select
                aria-label={t('history.range')}
                value={rangeSeconds}
                onChange={event => {
                  setRangeSeconds(Number(event.target.value));
                  setValidationKey(undefined);
                }}
              >
                {availableRanges.map(item => (
                  <option key={item.value} value={item.value}>
                    {t(item.labelKey)}
                  </option>
                ))}
                <option value={-1}>{t('history.custom')}</option>
              </select>
            </Field>
          </div>

          {rangeSeconds === -1 && (
            <form className="history-custom" onSubmit={handleApplyRange}>
              <Field label={t('history.start')}>
                <input
                  aria-label={t('history.start')}
                  type="datetime-local"
                  value={fromInput}
                  onChange={event => setFromInput(event.target.value)}
                  required
                />
              </Field>
              <Field label={t('history.end')}>
                <input
                  aria-label={t('history.end')}
                  type="datetime-local"
                  value={toInput}
                  onChange={event => setToInput(event.target.value)}
                  required
                />
              </Field>
              <Button type="submit">{t('history.query')}</Button>
              {validationKey && (
                <p role="alert" className="error-text">
                  {t(validationKey)}
                </p>
              )}
            </form>
          )}

          {history.error && (
            <Alert tone="warning">
              {t('history.queryFailed', { error: history.error })}
              <Button tone="ghost" onClick={history.refresh}>
                {t('common:retry')}
              </Button>
            </Alert>
          )}

          {!!history.data?.errors.length && (
            <Alert tone="warning">
              {t('history.partialFailed', {
                metrics: history.data.errors
                  .map(id => (METRIC_NAME_KEYS[id] ? t(METRIC_NAME_KEYS[id]) : id))
                  .join(t('listSeparator')),
              })}
              <Button tone="ghost" onClick={history.refresh}>
                {t('common:retry')}
              </Button>
            </Alert>
          )}

          {history.loading && !history.data ? (
            <p role="status" className="muted">
              {t('history.loading')}
            </p>
          ) : history.data ? (
            <MetricChart
              title={t(activeGroup.labelKey)}
              unit={history.data.results[0]?.unit ?? ''}
              start={history.data.start}
              end={history.data.end}
              series={chartSeries}
            />
          ) : rangeSeconds === -1 && !customRange ? null : (
            <p className="muted">{t('history.empty')}</p>
          )}
        </>
      )}
    </section>
  );
}
