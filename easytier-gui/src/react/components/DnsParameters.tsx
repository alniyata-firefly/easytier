import { useTranslation } from 'react-i18next';
import { DnsRecordType } from '../../../../easytier-web/frontend-lib/src/generated/proto/core_config';
import { isConfigRecord, patchNodeRecord, patchNodeRow, type NodeConfigRecord } from '../lib/node-config';
import { Button, Field } from './ui';

export function DnsParameters({ value, onChange, busy }: { value: unknown; onChange: (value: NodeConfigRecord | undefined) => void; busy: boolean }) {
    const { t } = useTranslation('node-config');
    const dns = isConfigRecord(value) ? value : {};
    const zones = Array.isArray(dns.zone) ? dns.zone : [];
    const patch = (next: NodeConfigRecord) => onChange(patchNodeRecord(dns, next));
    const types = Object.keys(DnsRecordType).filter(key => !/^\d+$/.test(key) && key !== 'DNS_RECORD_TYPE_UNSPECIFIED');
    return <fieldset className="node-parameter-section form-stack" disabled={busy}>
        <legend>{t('dns.title')}</legend>
        <Field label={t('dns.mode')}><select value={value == null ? 'inherit' : 'custom'} onChange={event => onChange(event.target.value === 'inherit' ? undefined : { zone: [] })}>
            <option value="inherit">{t('preference.inherit')}</option><option value="custom">{t('lists.custom')}</option>
        </select></Field>
        {value != null && <><Field label={t('dns.domain')}><input value={typeof dns.domain === 'string' ? dns.domain : ''} onChange={event => patch({ domain: event.target.value || undefined })}/></Field>
            {zones.map((entry, index) => {
                const zone = isConfigRecord(entry) ? entry : {};
                const records = Array.isArray(zone.records) ? zone.records : [];
                const update = (next: NodeConfigRecord) => patch({ zone: patchNodeRow(zones, index, next) });
                return <div key={index} className="form-stack">
                    <div className="form-grid"><Field label={t('dns.origin')}><input value={String(zone.origin ?? '')} onChange={event => update({ origin: event.target.value })}/></Field>
                        <Field label="TTL"><input type="number" min={0} max={4294967295} value={zone.ttl == null ? '' : String(zone.ttl)} onChange={event => update({ ttl: event.target.value === '' ? undefined : Number(event.target.value) })}/></Field></div>
                    {records.map((record, row) => {
                        const item = isConfigRecord(record) ? record : {};
                        const edit = (next: NodeConfigRecord) => update({ records: patchNodeRow(records, row, next) });
                        return <div key={row} className="form-grid">
                            <Field label={t('dns.name')}><input value={String(item.name ?? '')} onChange={event => edit({ name: event.target.value })}/></Field>
                            <Field label={t('dns.type')}><select value={typeof item.type === 'number' ? DnsRecordType[item.type] : String(item.type ?? 'A')} onChange={event => edit({ type: event.target.value })}>{types.map(type => <option key={type}>{type}</option>)}</select></Field>
                            <Field label={t('dns.value')}><input value={String(item.value ?? '')} onChange={event => edit({ value: event.target.value })}/></Field>
                            <Field label="TTL"><input type="number" min={0} max={4294967295} value={item.ttl == null ? '' : String(item.ttl)} onChange={event => edit({ ttl: event.target.value === '' ? undefined : Number(event.target.value) })}/></Field>
                            <Button type="button" tone="ghost" onClick={() => update({ records: records.filter((_, i) => i !== row) })}>{t('dns.remove')}</Button>
                        </div>;
                    })}
                    <div className="form-actions"><Button type="button" tone="ghost" onClick={() => update({ records: [...records, { name: '@', type: 'A', value: '' }] })}>{t('dns.addRecord')}</Button>
                        <Button type="button" tone="ghost" onClick={() => patch({ zone: zones.filter((_, i) => i !== index) })}>{t('dns.removeZone')}</Button></div>
                </div>;
            })}
            <Button type="button" tone="ghost" onClick={() => patch({ zone: [...zones, { origin: '', records: [] }] })}>{t('dns.addZone')}</Button>
        </>}
    </fieldset>;
}
