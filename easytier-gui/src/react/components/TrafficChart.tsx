import { useId } from 'react';
import { useTranslation } from 'react-i18next';
import { formatQuantity } from '../../../../easytier-web/frontend-lib/src/modules/runtimeDisplay';
import { trafficPath, type TrafficPoint } from '../lib/traffic-history';

export function TrafficChart({ points, maxAgeMs = 300000 }: { points: TrafficPoint[]; maxAgeMs?: number }) {
  const { t } = useTranslation('client');
  const titleId = useId();

  if (!points.some(point => point.rx !== null || point.tx !== null)) {
    return (
      <div className="chart-empty muted" role="status">
        {t('resourceUnavailable')}
      </div>
    );
  }

  const width = 700;
  const height = 180;
  const left = window.matchMedia('(max-width: 600px)').matches ? 150 : 82;
  const right = 16;
  const top = 14;
  const bottom = 30;
  const end = points[points.length - 1].time;
  const start = end - maxAgeMs;
  const values = points
    .flatMap(point => [point.rx, point.tx])
    .filter((value): value is number => value !== null && Number.isFinite(value));
  const scale = Math.max(1, ...values) * 1.12;

  const x = (time: number) => left + ((time - start) / maxAgeMs) * (width - left - right);
  const y = (value: number) => height - bottom - (value / scale) * (height - top - bottom);

  const buildAreaPath = (direction: 'tx' | 'rx') => {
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
    for (const point of points) {
      const value = point[direction];
      if (value === null || !Number.isFinite(value)) {
        flush();
      } else {
        run.push([point.time, value]);
      }
    }
    flush();
    return segments.join(' ');
  };

  return (
    <figure className="metric-chart traffic-chart">
      <svg viewBox={`0 0 ${width} ${height}`} role="img" aria-labelledby={titleId}>
        <title id={titleId}>{t('trafficHistory')}</title>
        <defs>
          <linearGradient id={`${titleId}-tx`} x1="0" y1="0" x2="0" y2="1">
            <stop offset="0%" stopColor="var(--chart-1)" stopOpacity="0.22" />
            <stop offset="100%" stopColor="var(--chart-1)" stopOpacity="0" />
          </linearGradient>
          <linearGradient id={`${titleId}-rx`} x1="0" y1="0" x2="0" y2="1">
            <stop offset="0%" stopColor="var(--chart-2)" stopOpacity="0.22" />
            <stop offset="100%" stopColor="var(--chart-2)" stopOpacity="0" />
          </linearGradient>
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
            <text className="chart-axis-label" textAnchor="end" x={left - 10} y={y(scale * ratio) + 4}>
              {formatQuantity(Math.floor(scale * ratio), true)}/s
            </text>
          </g>
        ))}
        {[0, 0.5, 1].map(ratio => (
          <text
            key={ratio}
            className="chart-axis-label"
            textAnchor={ratio === 0 ? 'start' : ratio === 1 ? 'end' : 'middle'}
            x={x(start + ratio * maxAgeMs)}
            y={height - 6}
          >
            {ratio === 1 ? t('now') : t('minutesAgo', { value: (maxAgeMs * (1 - ratio)) / 60000 })}
          </text>
        ))}
        {(['tx', 'rx'] as const).map(direction => {
          const valid = points.filter(point => point[direction] !== null);
          const color = direction === 'tx' ? 'var(--chart-1)' : 'var(--chart-2)';
          const area = buildAreaPath(direction);
          return (
            <g key={direction}>
              {area && <path d={area} fill={`url(#${titleId}-${direction})`} />}
              <path
                data-direction={direction}
                d={trafficPath(points, direction, x, y)}
                fill="none"
                stroke={color}
                strokeWidth={2}
                strokeLinecap="round"
                strokeLinejoin="round"
              />
              {valid.length === 1 && <circle cx={x(valid[0].time)} cy={y(valid[0][direction]!)} r={3} fill={color} />}
            </g>
          );
        })}
      </svg>
      <figcaption className="chart-legend">
        <span>
          <i className="traffic-legend-tx" aria-hidden="true" />
          {t('upload')}
        </span>
        <span>
          <i className="traffic-legend-rx" aria-hidden="true" />
          {t('download')}
        </span>
      </figcaption>
    </figure>
  );
}
