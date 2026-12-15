import { useTranslation } from 'react-i18next';
import { RuntimeDisplay } from '../lib/shared';
type Stats = { active?: boolean; recovered?: unknown; tx_repairs?: unknown; rx_repairs?: unknown; tx_repair_bytes?: unknown; duplicates?: unknown; invalid_packets?: unknown };
export function FecStatus({ stats }: { stats?: Stats | null }) {
    const { t, i18n } = useTranslation('node-config');
    if (!stats?.active) return null;
    const count = (value: unknown) => RuntimeDisplay.counter(value)?.toLocaleString(i18n.language) ?? '—';
    const details = ['tx_repairs', 'rx_repairs', 'duplicates', 'invalid_packets'].map(key => `${t(`fecStats.${key}`)}: ${count(stats[key as keyof Stats])}`);
    details.push(`${t('fecStats.tx_repair_bytes')}: ${RuntimeDisplay.formatQuantity(stats.tx_repair_bytes, true)}`);
    return <div className="muted small" title={details.join('\n')}>FEC {t('fecStats.recovered', { value: count(stats.recovered) })}</div>;
}
