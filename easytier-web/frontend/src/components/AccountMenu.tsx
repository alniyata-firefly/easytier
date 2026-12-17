import { useEffect, useId, useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { Icon, LanguageSwitch, ThemeSwitch } from './ui';

export function AccountMenu({
  initial,
  onPassword,
  onLogout,
  busy = false,
}: {
  initial: string;
  onPassword: () => void;
  onLogout: () => void;
  busy?: boolean;
}) {
  const { t } = useTranslation('app');
  const [open, setOpen] = useState(false);
  const rootRef = useRef<HTMLDivElement>(null);
  const triggerRef = useRef<HTMLButtonElement>(null);
  const firstItemRef = useRef<HTMLButtonElement>(null);
  const popoverId = useId();

  useEffect(() => {
    if (!open) return;
    firstItemRef.current?.focus();
    const handleOutside = (event: PointerEvent | FocusEvent) => {
      if (event.target instanceof Node && !rootRef.current?.contains(event.target)) {
        setOpen(false);
      }
    };
    const handleKeyDown = (event: KeyboardEvent) => {
      if (event.key === 'Escape') {
        event.preventDefault();
        event.stopPropagation();
        setOpen(false);
        triggerRef.current?.focus();
      }
    };
    document.addEventListener('pointerdown', handleOutside);
    document.addEventListener('focusin', handleOutside);
    document.addEventListener('keydown', handleKeyDown);
    return () => {
      document.removeEventListener('pointerdown', handleOutside);
      document.removeEventListener('focusin', handleOutside);
      document.removeEventListener('keydown', handleKeyDown);
    };
  }, [open]);

  return (
    <div className="account-menu" ref={rootRef}>
      <button
        ref={triggerRef}
        type="button"
        className="account-trigger button ghost"
        aria-label={t('account.title')}
        aria-haspopup="dialog"
        aria-expanded={open}
        aria-controls={open ? popoverId : undefined}
        onClick={() => setOpen(value => !value)}
      >
        <span className="avatar" aria-hidden="true">
          {initial}
        </span>
      </button>
      {open && (
        <section className="account-popover" id={popoverId} role="dialog" aria-label={t('account.title')}>
          <button
            ref={firstItemRef}
            type="button"
            className="account-menu-item"
            onClick={() => {
              setOpen(false);
              onPassword();
            }}
          >
            <Icon name="settings" size={17} />
            <span>{t('password.title')}</span>
          </button>
          <div className="account-language">
            <span>{t('account.theme')}</span>
            <ThemeSwitch />
          </div>
          <div className="account-language">
            <span>{t('account.language')}</span>
            <LanguageSwitch appearance="menu" />
          </div>
          <a
            className="account-menu-item"
            href="/fonts/font-notices.html"
            target="_blank"
            rel="noreferrer"
            onClick={() => setOpen(false)}
          >
            <Icon name="info" size={17} />
            <span>{t('fontNotices')}</span>
          </a>
          <div className="account-menu-divider" />
          <button
            type="button"
            className="account-menu-item"
            disabled={busy}
            onClick={() => {
              setOpen(false);
              onLogout();
            }}
          >
            <Icon name="logout" size={17} />
            <span>{t('auth.logout')}</span>
          </button>
        </section>
      )}
    </div>
  );
}
