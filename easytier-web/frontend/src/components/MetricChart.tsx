import { useId, useMemo, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { formatDate } from '../lib/i18n';
import { ObservabilityDisplay } from '../lib/shared';
import { useMetricFormat } from './MetricFormat';

export type ChartSeries = { name: string; values: ObservabilityDisplay.HistoryPoint[] };

const CHART_COLORS = [
  'var(--chart-1, #0070ff)',
  'var(--chart-2, #2b8a57)',
  'var(--chart-3, #b88618)',
  'var(--chart-4, #64748b)',
];

export function MetricChart({
  title,
  unit,
  series,
  start,
  end,
}: {
  title: string;
  unit: string;
  series: ChartSeries[];
  start: number;
  end: number;
}) {
  const { t } = useTranslation('metrics');
  const metricFormat = useMetricFormat();
  const titleId = useId();
  const descriptionId = useId();
  const [selectedTime, setSelectedTime] = useState<number>();

  const width = 780;
  const height = 235;
  const left = 90;
  const right = 20;
  const top = 20;
  const bottom = 40;

  const validPoints = useMemo(
    () => series.flatMap(row => row.values.filter(point => point[1] !== null && Number.isFinite(point[1]))),
    [series],
  );
  const maximum = validPoints.reduce((max, point) => Math.max(max, point[1] ?? 0), 0);
  const scale = maximum > 0 ? maximum * 1.12 : 1;

  const x = (time: number) =>
    left + ((Math.max(start, Math.min(end, time)) - start) / Math.max(1, end - start)) * (width - left - right);
  const y = (value: number) => height - bottom - (value / scale) * (height - top - bottom);

  const times = useMemo(
    () => [...new Set(series.flatMap(row => row.values.map(point => point[0])))].sort((a, b) => a - b),
    [series],
  );
  const formatValue = (value: number | null | undefined) => metricFormat.history(value, unit);
  const formatTimeLabel = (time: number) => formatDate(time * 1000, { hour: '2-digit', minute: '2-digit' });

  const buildLinePath = (values: ObservabilityDisplay.HistoryPoint[]) => {
    let active = false;
    return values
      .map(([time, value]) => {
        if (value === null || !Number.isFinite(value)) {
          active = false;
          return '';
        }
        const segment = `${active ? 'L' : 'M'}${x(time).toFixed(2)},${y(value).toFixed(2)}`;
        active = true;
        return segment;
      })
      .join(' ');
  };

  const buildAreaPath = (values: ObservabilityDisplay.HistoryPoint[]) => {
    const baseline = y(0).toFixed(2);
    const segments: string[] = [];
    let run: Array<[number, number]> = [];
    const flush = () => {
      if (run.length < 2) {
        run = [];
        return;
      }
      const topEdge = run
        .map(([pointTime, pointValue], index) => `${index ? 'L' : 'M'}${x(pointTime).toFixed(2)},${y(pointValue).toFixed(2)}`)
        .join(' ');
      segments.push(
        `${topEdge} L${x(run[run.length - 1][0]).toFixed(2)},${baseline} L${x(run[0][0]).toFixed(2)},${baseline} Z`,
      );
      run = [];
    };
    for (const [time, value] of values) {
      if (value === null || !Number.isFinite(value)) {
        flush();
      } else {
        run.push([time, value]);
      }
    }
    flush();
    return segments.join(' ');
  };

  const selectNearestTime = (time: number) => {
    if (!times.length) return;
    setSelectedTime(
      times.reduce(
        (nearest, current) => (Math.abs(current - time) < Math.abs(nearest - time) ? current : nearest),
        times[0],
      ),
    );
  };

  if (!validPoints.length) {
    return <p className="chart-empty muted">{t('chart.empty')}</p>;
  }

  return (
    <figure className="metric-chart">
      <svg
        viewBox={`0 0 ${width} ${height}`}
        role="img"
        aria-labelledby={`${titleId} ${descriptionId}`}
        tabIndex={0}
        onPointerMove={event => {
          const box = event.currentTarget.getBoundingClientRect();
          const ratio = (((event.clientX - box.left) / box.width) * width - left) / (width - left - right);
          selectNearestTime(start + ratio * (end - start));
        }}
        onPointerLeave={() => setSelectedTime(undefined)}
        onKeyDown={event => {
          if (!['ArrowLeft', 'ArrowRight', 'Home', 'End'].includes(event.key)) return;
          event.preventDefault();
          const at = selectedTime === undefined ? times.length - 1 : times.indexOf(selectedTime);
          const next =
            event.key === 'Home'
              ? 0
              : event.key === 'End'
                ? times.length - 1
                : Math.max(0, Math.min(times.length - 1, at + (event.key === 'ArrowRight' ? 1 : -1)));
          setSelectedTime(times[next]);
        }}
      >
        <title id={titleId}>{title}</title>
        <desc id={descriptionId}>{t('chart.description')}</desc>
        <defs>
          {series.map((row, index) => (
            <linearGradient key={row.name} id={`${titleId}-fill-${index}`} x1="0" y1="0" x2="0" y2="1">
              <stop offset="0%" stopColor={CHART_COLORS[index % CHART_COLORS.length]} stopOpacity="0.22" />
              <stop offset="100%" stopColor={CHART_COLORS[index % CHART_COLORS.length]} stopOpacity="0" />
            </linearGradient>
          ))}
        </defs>
        {[0, 0.5, 1].map(ratio => (
          <g key={ratio}>
            <line
              className="chart-grid"
              x1={left}
              x2={width - right}
              y1={y(scale * ratio)}
              y2={y(scale * ratio)}
            />
            <text className="chart-axis-label" textAnchor="end" x={left - 12} y={y(scale * ratio) + 4}>
              {formatValue(scale * ratio)}
            </text>
          </g>
        ))}
        {[start, (start + end) / 2, end].map((time, index) => (
          <text
            className="chart-axis-label"
            key={index}
            textAnchor={index === 0 ? 'start' : index === 2 ? 'end' : 'middle'}
            x={x(time)}
            y={height - 10}
          >
            {formatTimeLabel(time)}
          </text>
        ))}
        {series.map((row, index) => {
          const area = buildAreaPath(row.values);
          const color = CHART_COLORS[index % CHART_COLORS.length];
          const nonNullPoints = row.values.filter(point => point[1] !== null);
          const selectedPoint =
            selectedTime === undefined
              ? undefined
              : row.values.find(point => point[0] === selectedTime && point[1] !== null && Number.isFinite(point[1]));
          return (
            <g key={row.name}>
              {area && <path className="chart-area" d={area} fill={`url(#${titleId}-fill-${index})`} />}
              <path
                className="chart-series"
                d={buildLinePath(row.values)}
                fill="none"
                stroke={color}
                strokeWidth={2}
                strokeLinecap="round"
                strokeLinejoin="round"
                strokeDasharray={index >= CHART_COLORS.length ? '5 3' : undefined}
              />
              {nonNullPoints.length === 1 &&
                nonNullPoints.map(point => (
                  <circle key={point[0]} cx={x(point[0])} cy={y(point[1]!)} r={3.5} fill={color} />
                ))}
              {selectedPoint && selectedPoint[1] !== null && (
                <circle
                  className="chart-point-active"
                  cx={x(selectedPoint[0])}
                  cy={y(selectedPoint[1])}
                  r={4}
                  fill={color}
                  stroke="var(--surface)"
                  strokeWidth={2}
                />
              )}
            </g>
          );
        })}
        {selectedTime !== undefined && (
          <line className="chart-cursor" x1={x(selectedTime)} x2={x(selectedTime)} y1={top} y2={height - bottom} />
        )}
      </svg>
      <figcaption className="chart-legend">
        {series.map((row, index) => (
          <span key={row.name}>
            <i style={{ backgroundColor: CHART_COLORS[index % CHART_COLORS.length] }} aria-hidden="true" />
            {row.name}
          </span>
        ))}
      </figcaption>
      <div className="chart-reading" role="status">
        <span>{selectedTime === undefined ? null : formatDate(selectedTime * 1000)}</span>
        {series.map(row => (
          <span key={row.name}>
            {t('chart.value', {
              name: row.name,
              value:
                selectedTime === undefined
                  ? '—'
                  : formatValue(row.values.find(point => point[0] === selectedTime)?.[1]),
            })}
          </span>
        ))}
      </div>
    </figure>
  );
}
