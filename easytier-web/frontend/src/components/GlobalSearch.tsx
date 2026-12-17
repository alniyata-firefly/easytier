import { useEffect, useId, useMemo, useRef, useState, type KeyboardEvent } from 'react';
import { useTranslation } from 'react-i18next';
import { buildDeviceInfo } from '../../../frontend-lib/src/modules/utils';
import type ApiClient from '../lib/api';
import { devicePath, navigate, networkPath } from '../lib/router';
import { Icon } from './ui';

type SearchResult = {
  id: string;
  label: string;
  detail: string;
  path: string;
  kind: 'devices' | 'networks' | 'tokens';
};

const SEARCH_DEBOUNCE_MS = 160;
const MAX_SEARCH_RESULTS = 12;

function resultIconName(kind: SearchResult['kind']): 'devices' | 'network' | 'key' {
  if (kind === 'devices') return 'devices';
  if (kind === 'networks') return 'network';
  return 'key';
}

export function GlobalSearch({
  api,
  external = false,
  route,
}: {
  api: ApiClient;
  external?: boolean;
  route: string;
}) {
  const { t } = useTranslation('app');
  const [query, setQuery] = useState('');
  const [open, setOpen] = useState(false);
  const [loading, setLoading] = useState(false);
  const [failed, setFailed] = useState(false);
  const [activeIndex, setActiveIndex] = useState(0);
  const [rows, setRows] = useState<SearchResult[]>([]);

  const rootRef = useRef<HTMLDivElement>(null);
  const inputRef = useRef<HTMLInputElement>(null);
  const listboxId = useId();

  const normalizedTerm = query.trim().toLocaleLowerCase();
  const results = useMemo(
    () =>
      rows
        .filter(row =>
          `${row.label} ${row.detail}`.toLocaleLowerCase().includes(normalizedTerm),
        )
        .slice(0, MAX_SEARCH_RESULTS),
    [rows, normalizedTerm],
  );

  useEffect(() => {
    setOpen(false);
  }, [route]);

  useEffect(() => {
    if (!open) return;

    const handleOutside = (event: PointerEvent | FocusEvent) => {
      if (event.target instanceof Node && !rootRef.current?.contains(event.target)) {
        setOpen(false);
      }
    };

    document.addEventListener('pointerdown', handleOutside);
    document.addEventListener('focusin', handleOutside);
    return () => {
      document.removeEventListener('pointerdown', handleOutside);
      document.removeEventListener('focusin', handleOutside);
    };
  }, [open]);

  useEffect(() => {
    if (!open || !normalizedTerm) {
      setLoading(false);
      return;
    }

    let current = true;
    setLoading(true);
    setFailed(false);

    const timer = setTimeout(async () => {
      const [devices, networks, tokens] = await Promise.allSettled([
        api.list_machines(),
        external ? Promise.resolve([]) : api.list_networks(),
        external ? Promise.resolve([]) : api.list_device_access_tokens(),
      ]);
      if (!current) return;

      const nextRows: SearchResult[] = [];
      if (devices.status === 'fulfilled') {
        for (const raw of devices.value) {
          const device = buildDeviceInfo(raw);
          nextRows.push({
            id: `device:${device.machine_id}`,
            label: device.alias || device.hostname || device.machine_id,
            detail: [device.public_ip, device.machine_id].filter(Boolean).join(' · '),
            path: devicePath(device.machine_id, device.running_network_instances?.[0]),
            kind: 'devices',
          });
        }
      }
      if (networks.status === 'fulfilled') {
        for (const network of networks.value) {
          nextRows.push({
            id: `network:${network.network_id}`,
            label: network.display_name,
            detail: [network.network_name, network.virtual_cidr]
              .filter(Boolean)
              .join(' · '),
            path: networkPath(network.network_id),
            kind: 'networks',
          });
        }
      }
      if (tokens.status === 'fulfilled') {
        for (const token of tokens.value) {
          nextRows.push({
            id: `token:${token.id}`,
            label: token.label,
            detail: token.machine_id || token.id,
            path: `/h/tokens?q=${encodeURIComponent(token.label)}`,
            kind: 'tokens',
          });
        }
      }

      setRows(nextRows);
      setActiveIndex(0);
      setFailed([devices, networks, tokens].some(entry => entry.status === 'rejected'));
      setLoading(false);
    }, SEARCH_DEBOUNCE_MS);

    return () => {
      current = false;
      clearTimeout(timer);
    };
  }, [api, external, open, normalizedTerm]);

  const showPopover = open && !!normalizedTerm;

  const selectResult = (row: SearchResult) => {
    setOpen(false);
    setQuery('');
    navigate(row.path);
  };

  const handleKeyDown = (event: KeyboardEvent<HTMLInputElement>) => {
    if (event.key === 'Escape') {
      event.preventDefault();
      setOpen(false);
      return;
    }
    if (event.key === 'ArrowDown' || event.key === 'ArrowUp') {
      event.preventDefault();
      setOpen(true);
      const step = event.key === 'ArrowDown' ? 1 : -1;
      setActiveIndex(currentIndex =>
        results.length ? (currentIndex + step + results.length) % results.length : 0,
      );
      return;
    }
    if (event.key === 'Enter' && showPopover && results[activeIndex]) {
      event.preventDefault();
      selectResult(results[activeIndex]);
    }
  };

  return (
    <div className="global-search" ref={rootRef}>
      <Icon name="search" size={17} />
      <input
        ref={inputRef}
        type="search"
        role="combobox"
        aria-label={t('search.label')}
        aria-autocomplete="list"
        aria-expanded={showPopover}
        aria-controls={showPopover ? listboxId : undefined}
        aria-activedescendant={
          showPopover && results[activeIndex] ? `${listboxId}-${activeIndex}` : undefined
        }
        placeholder={t('search.placeholder')}
        value={query}
        onFocus={() => setOpen(true)}
        onChange={event => {
          setQuery(event.target.value);
          setActiveIndex(0);
          setOpen(true);
        }}
        onKeyDown={handleKeyDown}
      />

      {showPopover && (
        <div className="global-search-popover" aria-label={t('search.results')}>
          {loading && <p role="status">{t('search.loading')}</p>}
          {failed && !loading && <p role="status">{t('search.partial')}</p>}
          <div id={listboxId} role="listbox" aria-label={t('search.results')}>
            {results.map((row, itemIndex) => (
              <a
                href={`#${row.path}`}
                id={`${listboxId}-${itemIndex}`}
                key={row.id}
                role="option"
                aria-selected={activeIndex === itemIndex}
                className={`global-search-result ${activeIndex === itemIndex ? 'selected' : ''}`}
                onPointerMove={() => setActiveIndex(itemIndex)}
                onClick={event => {
                  event.preventDefault();
                  selectResult(row);
                }}
              >
                <Icon name={resultIconName(row.kind)} size={17} />
                <span>
                  <strong>{row.label}</strong>
                  <small>
                    {t(`nav.${row.kind}`)} · {row.detail}
                  </small>
                </span>
              </a>
            ))}
          </div>
          {!loading && !results.length && <p role="status">{t('search.empty')}</p>}
        </div>
      )}
    </div>
  );
}
