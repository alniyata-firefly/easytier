import {
  cloneElement,
  createContext,
  isValidElement,
  useCallback,
  useContext,
  useEffect,
  useId,
  useRef,
  useState,
  type ButtonHTMLAttributes,
  type ReactElement,
  type ReactNode,
} from 'react';
import { useTranslation } from 'react-i18next';
import brandMarkUrl from '../../../../assets/brand/easytier.svg?url';
import { isLanguage } from '../lib/i18n';
import { supportedThemes, useTheme, type ThemeMode } from '../lib/theme';

export function LanguageSwitch({
  className = '',
  appearance = 'select',
}: {
  className?: string;
  appearance?: 'select' | 'menu';
}) {
  const { t, i18n } = useTranslation('common');
  const [open, setOpen] = useState(false);
  const rootRef = useRef<HTMLDivElement>(null);
  const triggerRef = useRef<HTMLButtonElement>(null);
  const menuId = useId();

  useEffect(() => {
    if (!open) return;
    const handleOutside = (event: PointerEvent) => {
      if (!rootRef.current?.contains(event.target as Node)) setOpen(false);
    };
    document.addEventListener('pointerdown', handleOutside);
    rootRef.current?.querySelector<HTMLButtonElement>('[aria-checked="true"]')?.focus();
    return () => document.removeEventListener('pointerdown', handleOutside);
  }, [open]);

  if (appearance === 'menu') {
    return (
      <div
        ref={rootRef}
        className={`language-switcher language-menu ${className}`}
        onBlur={event => {
          if (!event.currentTarget.contains(event.relatedTarget as Node)) setOpen(false);
        }}
        onKeyDown={event => {
          if (event.key === 'Escape' && open) {
            event.preventDefault();
            event.stopPropagation();
            setOpen(false);
            triggerRef.current?.focus();
          }
          if (open && ['ArrowDown', 'ArrowUp', 'Home', 'End'].includes(event.key)) {
            event.preventDefault();
            const items = Array.from(rootRef.current?.querySelectorAll<HTMLButtonElement>('[role="menuitemradio"]') ?? []);
            const at = items.indexOf(document.activeElement as HTMLButtonElement);
            const next =
              event.key === 'Home'
                ? 0
                : event.key === 'End'
                  ? items.length - 1
                  : (at + (event.key === 'ArrowDown' ? 1 : -1) + items.length) % items.length;
            items[next]?.focus();
          }
        }}
      >
        <button
          ref={triggerRef}
          type="button"
          className="language-trigger"
          aria-label={t('language.label')}
          aria-haspopup="menu"
          aria-expanded={open}
          aria-controls={open ? menuId : undefined}
          onClick={() => setOpen(value => !value)}
          onKeyDown={event => {
            if (event.key === 'ArrowDown' || event.key === 'ArrowUp') {
              event.preventDefault();
              setOpen(true);
            }
          }}
        >
          <span>{t(i18n.resolvedLanguage === 'en' ? 'language.en' : 'language.zhCN')}</span>
          <Icon name="chevronDown" size={14} />
        </button>
        {open && (
          <div className="language-options" id={menuId} role="menu" aria-label={t('language.label')}>
            {(['zh-CN', 'en'] as const).map(language => (
              <button
                key={language}
                type="button"
                role="menuitemradio"
                tabIndex={-1}
                aria-checked={i18n.resolvedLanguage === language}
                onClick={() => {
                  void i18n.changeLanguage(language);
                  setOpen(false);
                  triggerRef.current?.focus();
                }}
              >
                <span>{t(language === 'en' ? 'language.en' : 'language.zhCN')}</span>
                {i18n.resolvedLanguage === language ? <Icon name="check" size={14} /> : null}
              </button>
            ))}
          </div>
        )}
      </div>
    );
  }

  return (
    <label className={`language-switcher ${className}`}>
      <span className="sr-only">{t('language.label')}</span>
      <select
        aria-label={t('language.label')}
        value={i18n.resolvedLanguage === 'en' ? 'en' : 'zh-CN'}
        onChange={event => {
          if (isLanguage(event.target.value)) void i18n.changeLanguage(event.target.value);
        }}
      >
        <option value="zh-CN">{t('language.zhCN')}</option>
        <option value="en">{t('language.en')}</option>
      </select>
    </label>
  );
}

const THEME_ICONS: Record<ThemeMode, string> = {
  system: 'monitor',
  light: 'sun',
  dark: 'moon',
};

export function ThemeSwitch({
  className = '',
  appearance = 'menu',
}: {
  className?: string;
  appearance?: 'menu' | 'icon';
}) {
  const { t } = useTranslation('app');
  const [mode, setMode] = useTheme();
  const [open, setOpen] = useState(false);
  const rootRef = useRef<HTMLDivElement>(null);
  const triggerRef = useRef<HTMLButtonElement>(null);
  const menuId = useId();

  useEffect(() => {
    if (!open) return;
    const handleOutside = (event: PointerEvent) => {
      if (!rootRef.current?.contains(event.target as Node)) setOpen(false);
    };
    document.addEventListener('pointerdown', handleOutside);
    rootRef.current?.querySelector<HTMLButtonElement>('[aria-checked="true"]')?.focus();
    return () => document.removeEventListener('pointerdown', handleOutside);
  }, [open]);

  return (
    <div
      ref={rootRef}
      className={`language-switcher language-menu theme-switcher ${appearance === 'icon' ? 'theme-icon-switcher' : ''} ${className}`}
      onBlur={event => {
        if (!event.currentTarget.contains(event.relatedTarget as Node)) setOpen(false);
      }}
      onKeyDown={event => {
        if (event.key === 'Escape' && open) {
          event.preventDefault();
          event.stopPropagation();
          setOpen(false);
          triggerRef.current?.focus();
        }
        if (open && ['ArrowDown', 'ArrowUp', 'Home', 'End'].includes(event.key)) {
          event.preventDefault();
          const items = Array.from(rootRef.current?.querySelectorAll<HTMLButtonElement>('[role="menuitemradio"]') ?? []);
          const at = items.indexOf(document.activeElement as HTMLButtonElement);
          const next =
            event.key === 'Home'
              ? 0
              : event.key === 'End'
                ? items.length - 1
                : (at + (event.key === 'ArrowDown' ? 1 : -1) + items.length) % items.length;
          items[next]?.focus();
        }
      }}
    >
      <button
        ref={triggerRef}
        type="button"
        className={appearance === 'icon' ? 'button ghost icon-only theme-icon-trigger' : 'language-trigger'}
        aria-label={t('account.theme')}
        title={`${t('account.theme')}: ${t(`account.themes.${mode}`)}`}
        aria-haspopup="menu"
        aria-expanded={open}
        aria-controls={open ? menuId : undefined}
        onClick={() => setOpen(value => !value)}
        onKeyDown={event => {
          if (event.key === 'ArrowDown' || event.key === 'ArrowUp') {
            event.preventDefault();
            setOpen(true);
          }
        }}
      >
        {appearance === 'icon' ? (
          <Icon name={THEME_ICONS[mode]} size={16} />
        ) : (
          <>
            <span className="theme-trigger-label">
              <Icon name={THEME_ICONS[mode]} size={14} />
              <span>{t(`account.themes.${mode}`)}</span>
            </span>
            <Icon name="chevronDown" size={14} />
          </>
        )}
      </button>
      {open && (
        <div className="language-options" id={menuId} role="menu" aria-label={t('account.theme')}>
          {supportedThemes.map(option => (
            <button
              key={option}
              type="button"
              role="menuitemradio"
              tabIndex={-1}
              aria-checked={mode === option}
              onClick={() => {
                setMode(option);
                setOpen(false);
                triggerRef.current?.focus();
              }}
            >
              <span className="theme-trigger-label">
                <Icon name={THEME_ICONS[option]} size={14} />
                <span>{t(`account.themes.${option}`)}</span>
              </span>
              {mode === option ? <Icon name="check" size={14} /> : null}
            </button>
          ))}
        </div>
      )}
    </div>
  );
}

export function BrandMark({ size = 24 }: { size?: number }) {
  return (
    <img
      src={brandMarkUrl}
      alt=""
      aria-hidden="true"
      width={size}
      height={size}
      draggable={false}
      style={{ flexShrink: 0, aspectRatio: '1', objectFit: 'contain' }}
    />
  );
}

// 围绕圆心按 45° 等距旋转生成 8 个相同的齿轮外廓路径。
const settingsOutline =
  Array.from({ length: 8 }, (_, tooth) =>
    [
      [-22.5, 7],
      [-12, 7],
      [-12, 9],
      [12, 9],
      [12, 7],
      [22.5, 7],
    ].map(([angle, radius]) => {
      const radians = ((tooth * 45 + angle) * Math.PI) / 180;
      return `${(12 + radius * Math.cos(radians)).toFixed(6)},${(12 + radius * Math.sin(radians)).toFixed(6)}`;
    }),
  )
    .flat()
    .map((point, index) => `${index ? 'L' : 'M'}${point}`)
    .join(' ') + ' Z';

export function Icon({ name, size = 20 }: { name: string; size?: number }) {
  const shapes: Record<string, ReactNode> = {
    dashboard: (
      <>
        <rect x="3" y="3" width="7" height="7" rx="2" />
        <rect x="14" y="3" width="7" height="7" rx="2" />
        <rect x="3" y="14" width="7" height="7" rx="2" />
        <rect x="14" y="14" width="7" height="7" rx="2" />
      </>
    ),
    devices: (
      <>
        <rect x="3" y="4" width="18" height="12" rx="3" />
        <path d="M8 21h8m-4-5v5" />
      </>
    ),
    key: (
      <>
        <circle cx="8" cy="9" r="5" />
        <path d="m12 13 8 8m-3-3 3-3m-6 0 3-3" />
      </>
    ),
    activity: <path d="M2 12h4l3-8 6 16 3-8h4" />,
    refresh: (
      <>
        <path d="M20 7v5h-5M4 17v-5h5" />
        <path d="M6 7a7 7 0 0 1 12-1l2 6M4 12l2 6a7 7 0 0 0 12-1" />
      </>
    ),
    plus: <path d="M12 4v16M4 12h16" />,
    add: <path d="M12 4v16M4 12h16" />,
    close: <path d="m6 6 12 12M6 18 18 6" />,
    check: <path d="m5 12 4 4L19 6" />,
    edit: (
      <>
        <path d="m15 4 5 5-11 11H4v-5Z" />
        <path d="m13 6 5 5" />
      </>
    ),
    trash: <path d="M3 6h18M9 6V3h6v3M6 6l1 15h10l1-15M10 10v7m4-7v7" />,
    delete: <path d="M3 6h18M9 6V3h6v3M6 6l1 15h10l1-15M10 10v7m4-7v7" />,
    copy: (
      <>
        <rect x="8" y="8" width="13" height="13" rx="2" />
        <path d="M16 5V3H3v13h2" />
      </>
    ),
    eye: (
      <>
        <path d="M2 12s4-7 10-7 10 7 10 7-4 7-10 7S2 12 2 12Z" />
        <circle cx="12" cy="12" r="3" />
      </>
    ),
    menu: <path d="M4 6h16M4 12h16M4 18h16" />,
    logout: <path d="M9 4H4v16h5m5-16 7 8-7 8m-6-8h13" />,
    shield: (
      <>
        <path d="m12 3 8 3v6c0 5-8 9-8 9s-8-4-8-9V6Z" />
        <path d="m8 12 3 3 5-6" />
      </>
    ),
    chevronDown: <path d="m6 9 6 6 6-6" />,
    arrow: <path d="m9 5 7 7-7 7" />,
    up: <path d="M12 20V4m-6 6 6-6 6 6" />,
    down: <path d="M12 4v16m-6-6 6 6 6-6" />,
    server: (
      <>
        <rect x="3" y="3" width="18" height="7" rx="2" />
        <rect x="3" y="14" width="18" height="7" rx="2" />
        <path d="M7 6h.01M7 17h.01m4-11h6m-6 11h6" />
      </>
    ),
    gateway: (
      <>
        <rect x="3" y="5" width="18" height="10" rx="2" />
        <path d="M7 9h.01M10 9h.01m4 0h3M12 15v4m-5 0h10" />
      </>
    ),
    router: (
      <>
        <rect x="3" y="11" width="18" height="8" rx="2" />
        <path d="M6 11V5m12 6V5M7 15h.01M10 15h.01m4 0h3" />
      </>
    ),
    pc: (
      <>
        <rect x="3" y="3" width="18" height="13" rx="1.5" />
        <path d="M12 16v4m-4 0h8" />
      </>
    ),
    mobile: (
      <>
        <rect x="7" y="2" width="10" height="20" rx="2" />
        <path d="M10 5h4m-2 14h.01" />
      </>
    ),
    cloud: <path d="M6.5 19h11a4.5 4.5 0 0 0 .3-9 6 6 0 0 0-11.6-1.3A5.2 5.2 0 0 0 6.5 19Z" />,
    switch: (
      <>
        <rect x="2" y="7" width="20" height="10" rx="1.5" />
        {[5, 9, 13, 17].map(x => (
          <rect key={x} x={x} y="11" width="2" height="3" rx=".25" />
        ))}
        <path d="M5 9h.01m4 0h.01m4 0h.01m4 0h.01" />
      </>
    ),
    settings: (
      <>
        <circle cx="12" cy="12" r="3" />
        <path d={settingsOutline} />
      </>
    ),
    clock: (
      <>
        <circle cx="12" cy="12" r="9" />
        <path d="M12 6v6l4 2" />
      </>
    ),
    search: (
      <>
        <circle cx="10" cy="10" r="6" />
        <path d="m15 15 6 6" />
      </>
    ),
    info: (
      <>
        <circle cx="12" cy="12" r="9" />
        <path d="M12 11v6m0-10h.01" />
      </>
    ),
    pause: <path d="M8 5v14m8-14v14" />,
    play: <path d="m7 4 14 8-14 8Z" />,
    download: <path d="M12 3v12m-5-5 5 5 5-5M4 16v5h16v-5" />,
    sun: (
      <>
        <circle cx="12" cy="12" r="4" />
        <path d="M12 2v2m0 16v2M4.93 4.93l1.41 1.41m11.32 11.32 1.41 1.41M2 12h2m16 0h2M4.93 19.07l1.41-1.41m11.32-11.32 1.41-1.41" />
      </>
    ),
    moon: <path d="M20.5 14.5A8.5 8.5 0 1 1 9.5 3.5a7 7 0 0 0 11 11Z" />,
    monitor: (
      <>
        <rect x="3" y="4" width="18" height="12" rx="2" />
        <path d="M8 20h8m-4-4v4" />
      </>
    ),
  };

  if (!Object.prototype.hasOwnProperty.call(shapes, name)) {
    const mask = `url("${brandMarkUrl.replace(/"/g, '%22')}")`;
    return (
      <svg
        width={size}
        height={size}
        viewBox="0 0 24 24"
        preserveAspectRatio="xMidYMid meet"
        aria-hidden="true"
        style={{
          flexShrink: 0,
          aspectRatio: '1',
          backgroundColor: 'currentColor',
          maskImage: mask,
          WebkitMaskImage: mask,
          maskSize: 'contain',
          WebkitMaskSize: 'contain',
          maskPosition: 'center',
          WebkitMaskPosition: 'center',
          maskRepeat: 'no-repeat',
          WebkitMaskRepeat: 'no-repeat',
        }}
      />
    );
  }

  return (
    <svg
      width={size}
      height={size}
      viewBox="0 0 24 24"
      preserveAspectRatio="xMidYMid meet"
      fill="none"
      stroke="currentColor"
      strokeWidth="1.5"
      strokeLinecap="round"
      strokeLinejoin="round"
      aria-hidden="true"
      style={{ flexShrink: 0, aspectRatio: '1' }}
    >
      {shapes[name]}
    </svg>
  );
}

export function Button({
  children,
  icon,
  busy,
  tone = 'primary',
  className = '',
  disabled,
  ...props
}: ButtonHTMLAttributes<HTMLButtonElement> & {
  icon?: string;
  busy?: boolean;
  tone?: 'primary' | 'danger' | 'ghost';
}) {
  const { t } = useTranslation('common');
  return (
    <button
      type="button"
      {...props}
      disabled={disabled || busy}
      className={`button ${tone} ${icon && !children ? 'icon-only' : ''} ${className}`}
      aria-busy={busy || undefined}
    >
      {icon ? <Icon name={icon} /> : null}
      {busy ? <span className={icon && !children ? 'sr-only' : undefined}>{t('busy')}</span> : children}
    </button>
  );
}

export function Panel({
  title,
  action,
  children,
  className = '',
}: {
  title?: ReactNode;
  action?: ReactNode;
  children: ReactNode;
  className?: string;
}) {
  return (
    <section className={`panel ${className}`}>
      {title || action ? (
        <header className="panel-heading">
          {title ? <h2>{title}</h2> : null}
          {action ? <div className="actions">{action}</div> : null}
        </header>
      ) : null}
      {children}
    </section>
  );
}

export function Field({ label, error, children }: { label: string; error?: string; children: ReactNode }) {
  const id = useId();
  const isControl =
    isValidElement(children) &&
    typeof children.type === 'string' &&
    ['input', 'textarea', 'select'].includes(children.type);
  const child = children as ReactElement<Record<string, unknown>>;
  const controlId = isControl ? (typeof child.props.id === 'string' ? child.props.id : id) : undefined;
  const descriptions =
    [isControl ? child.props['aria-describedby'] : undefined, error ? `${id}-error` : undefined]
      .filter(Boolean)
      .join(' ') || undefined;

  return (
    <label className="field" htmlFor={controlId}>
      <span className="field-label">{label}</span>
      {isControl
        ? cloneElement(child, {
            id: controlId,
            'aria-label': child.props['aria-label'] ?? label,
            'aria-describedby': descriptions,
            'aria-invalid': error ? true : undefined,
          })
        : children}
      {error ? (
        <small id={`${id}-error`} className="field-error">
          {error}
        </small>
      ) : null}
    </label>
  );
}

export function Alert({
  children,
  tone = 'info',
}: {
  children: ReactNode;
  tone?: 'info' | 'error' | 'success' | 'warning';
}) {
  return (
    <div className={`alert ${tone}`} role={tone === 'error' ? 'alert' : 'status'}>
      <Icon name={tone === 'success' ? 'check' : 'info'} />
      <div>{children}</div>
    </div>
  );
}

export function Empty({ title, action }: { title: string; action?: ReactNode }) {
  return (
    <div className="empty">
      <span className="empty-symbol">
        <Icon name="network" size={32} />
      </span>
      <h3>{title}</h3>
      {action}
    </div>
  );
}

export function Status({ state, label }: { state: string; label?: string }) {
  const { t } = useTranslation('common');
  return (
    <span className={`status ${state}`}>
      <span aria-hidden="true" className="status-dot" />
      {label ?? t(`status.${state}`, { defaultValue: state })}
    </span>
  );
}

export function Dialog({
  open,
  title,
  onClose,
  children,
  footer,
  wide = false,
}: {
  open: boolean;
  title: string;
  onClose: () => void;
  children: ReactNode;
  footer?: ReactNode;
  wide?: boolean;
}) {
  const { t } = useTranslation('common');
  const dialogRef = useRef<HTMLDialogElement>(null);
  const titleId = useId();

  useEffect(() => {
    const element = dialogRef.current;
    if (!element) return;
    if (open && !element.open) element.showModal();
    if (!open && element.open) element.close();
  }, [open]);

  return (
    <dialog
      ref={dialogRef}
      aria-labelledby={titleId}
      className={`dialog ${wide ? 'wide' : ''}`}
      onCancel={event => {
        event.preventDefault();
        onClose();
      }}
      onClick={event => {
        if (event.target === event.currentTarget) {
          const rect = event.currentTarget.getBoundingClientRect();
          if (
            event.clientX < rect.left ||
            event.clientX > rect.right ||
            event.clientY < rect.top ||
            event.clientY > rect.bottom
          ) {
            onClose();
          }
        }
      }}
    >
      <header className="panel-heading">
        <h2 id={titleId}>{title}</h2>
        <Button tone="ghost" icon="close" aria-label={t('closeDialog')} onClick={onClose} />
      </header>
      <div className="dialog-body">{children}</div>
      {footer ? <footer className="dialog-footer">{footer}</footer> : null}
    </dialog>
  );
}

export function Tabs({
  items,
  value,
  onChange,
}: {
  items: Array<{ id: string; label: string; count?: number }>;
  value: string;
  onChange: (id: string) => void;
}) {
  const { t } = useTranslation('common');
  return (
    <div className="tabs" role="tablist" aria-label={t('detailTabs')}>
      {items.map((item, index) => (
        <button
          key={item.id}
          role="tab"
          type="button"
          aria-selected={value === item.id}
          tabIndex={value === item.id ? 0 : -1}
          className={value === item.id ? 'selected' : ''}
          onClick={() => onChange(item.id)}
          onKeyDown={event => {
            if (!['ArrowLeft', 'ArrowRight', 'Home', 'End'].includes(event.key)) return;
            event.preventDefault();
            const target =
              event.key === 'Home'
                ? 0
                : event.key === 'End'
                  ? items.length - 1
                  : (index + (event.key === 'ArrowRight' ? 1 : -1) + items.length) % items.length;
            onChange(items[target].id);
            (event.currentTarget.parentElement?.children[target] as HTMLElement)?.focus();
          }}
        >
          {item.label}
          {item.count !== undefined ? <span className="tab-count">{item.count}</span> : null}
        </button>
      ))}
    </div>
  );
}

export type NoticeMessage = string | { key: string; ns?: string; values?: Record<string, unknown> };
type NoticeFn = (message: NoticeMessage, tone?: 'success' | 'error' | 'info') => void;

const NoticeContext = createContext<NoticeFn>(() => {});

export const useNotice = () => useContext(NoticeContext);

export function NoticeProvider({ children }: { children: ReactNode }) {
  const { t } = useTranslation('common');
  const [notices, setNotices] = useState<Array<{ id: number; message: NoticeMessage; tone: 'success' | 'error' | 'info' }>>(
    [],
  );
  const nextIdRef = useRef(0);
  const timersRef = useRef<ReturnType<typeof setTimeout>[]>([]);

  useEffect(() => () => timersRef.current.forEach(clearTimeout), []);

  const notify: NoticeFn = useCallback((message, tone = 'success') => {
    const id = ++nextIdRef.current;
    setNotices(previous => [...previous.slice(-2), { id, message, tone }]);
    const timer = setTimeout(() => {
      setNotices(previous => previous.filter(item => item.id !== id));
      timersRef.current = timersRef.current.filter(handle => handle !== timer);
    }, 6000);
    timersRef.current.push(timer);
  }, []);

  return (
    <NoticeContext.Provider value={notify}>
      {children}
      <div className="notices" aria-live="polite">
        {notices.map(item => (
          <div className={`notice ${item.tone}`} key={item.id}>
            <Icon name={item.tone === 'success' ? 'check' : 'info'} />
            <span>
              {typeof item.message === 'string'
                ? item.message
                : t(item.message.key, { ...item.message.values, ns: item.message.ns ?? 'common' })}
            </span>
            <button
              type="button"
              aria-label={t('closeNotice')}
              onClick={() => setNotices(previous => previous.filter(row => row.id !== item.id))}
            >
              <Icon name="close" size={16} />
            </button>
          </div>
        ))}
      </div>
    </NoticeContext.Provider>
  );
}
