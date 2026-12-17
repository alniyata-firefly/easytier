import { useEffect, useState, type FormEvent } from 'react';
import { useTranslation } from 'react-i18next';
import { Alert, BrandMark, Button, Field, LanguageSwitch, Panel, ThemeSwitch } from '../components/ui';
import type ApiClient from '../lib/api';
import { errorMessage } from '../lib/hooks';

export function LoginPage({ api, onLogin }: { api: ApiClient; onLogin: () => void }) {
  const { t } = useTranslation('app');
  const [username, setUsername] = useState('');
  const [password, setPassword] = useState('');
  const [captcha, setCaptcha] = useState('');
  const [registerMode, setRegisterMode] = useState(false);
  const [registrationEnabled, setRegistrationEnabled] = useState(false);
  const [oidcEnabled, setOidcEnabled] = useState(false);
  const [busy, setBusy] = useState(false);
  const [errorKind, setErrorKind] = useState<'registration' | 'login'>();
  const [failure, setFailure] = useState<unknown>();
  const [accountCreated, setAccountCreated] = useState(false);
  const [captchaStamp, setCaptchaStamp] = useState(0);

  useEffect(() => {
    let active = true;
    Promise.allSettled([api.get_auth_config(), api.getOidcConfig()]).then(([auth, sso]) => {
      if (!active) return;
      if (auth.status === 'fulfilled') setRegistrationEnabled(auth.value.registration_enabled);
      if (sso.status === 'fulfilled') setOidcEnabled(sso.value.enabled);
    });
    return () => {
      active = false;
    };
  }, [api]);

  const handleSubmit = async (event: FormEvent) => {
    event.preventDefault();
    if (busy) return;
    setBusy(true);
    setErrorKind(undefined);
    setFailure(undefined);
    setAccountCreated(false);
    try {
      if (registerMode) {
        const result = await api.register({
          credentials: { username: username.trim(), password },
          captcha,
        });
        if (!result.success) {
          setErrorKind('registration');
          setCaptchaStamp(Date.now());
          return;
        }
        setRegisterMode(false);
        setPassword('');
        setCaptcha('');
        setAccountCreated(true);
      } else {
        const result = await api.login({ username: username.trim(), password });
        if (!result.success) {
          setErrorKind('login');
          return;
        }
        setPassword('');
        onLogin();
      }
    } catch (error) {
      setFailure(error);
    } finally {
      setBusy(false);
    }
  };

  return (
    <main className="login-layout login-page">
      <header className="login-header">
        <div className="login-brand">
          <span className="brand-mark">
            <BrandMark size={22} />
          </span>
          <strong>EasyTier</strong>
        </div>
      </header>
      <div className="login-content">
        <Panel className="login-panel">
          <h1>{t(registerMode ? 'auth.register' : 'auth.title')}</h1>
          <form className="form-stack" onSubmit={handleSubmit}>
            {errorKind || failure ? (
              <Alert tone="error">{errorKind ? t(`auth.errors.${errorKind}`) : errorMessage(failure)}</Alert>
            ) : null}
            {accountCreated ? <Alert tone="success">{t('auth.created')}</Alert> : null}
            <Field label={t('auth.username')}>
              <input
                id="username"
                autoComplete="username"
                required
                maxLength={64}
                value={username}
                onChange={event => setUsername(event.target.value)}
                disabled={busy}
              />
            </Field>
            <Field label={t('auth.password')}>
              <input
                id="password"
                type="password"
                autoComplete={registerMode ? 'new-password' : 'current-password'}
                required
                value={password}
                onChange={event => setPassword(event.target.value)}
                disabled={busy}
              />
            </Field>
            {registerMode ? (
              <Field label={t('auth.captcha')}>
                <div className="actions">
                  <input
                    aria-label={t('auth.captcha')}
                    value={captcha}
                    onChange={event => setCaptcha(event.target.value)}
                    required
                    autoComplete="off"
                    disabled={busy}
                  />
                  <button
                    type="button"
                    className="captcha-button"
                    onClick={() => setCaptchaStamp(Date.now())}
                    aria-label={t('auth.refreshCaptcha')}
                    disabled={busy}
                  >
                    <img src={`${api.captcha_url()}?r=${captchaStamp}`} alt={t('auth.captcha')} />
                  </button>
                </div>
              </Field>
            ) : null}
            <Button type="submit" busy={busy} className="full">
              {t(registerMode ? 'auth.register' : 'auth.login')}
            </Button>
            {oidcEnabled && !registerMode ? (
              <a className="button ghost full" href={api.oidcLoginUrl()}>
                {t('auth.sso')}
              </a>
            ) : null}
          </form>
          {registrationEnabled ? (
            <div className="login-extra">
              <Button
                tone="ghost"
                disabled={busy}
                onClick={() => {
                  setRegisterMode(!registerMode);
                  setErrorKind(undefined);
                  setFailure(undefined);
                  setAccountCreated(false);
                  setPassword('');
                }}
              >
                {t(registerMode ? 'auth.backToLogin' : 'auth.register')}
              </Button>
            </div>
          ) : null}
          <footer className="login-footer">
            <div className="login-footer-controls">
              <ThemeSwitch className="login-theme" />
              <LanguageSwitch className="login-language" appearance="menu" />
            </div>
            <a href="/fonts/font-notices.html" target="_blank" rel="noreferrer">
              {t('fontNotices')}
            </a>
          </footer>
        </Panel>
      </div>
    </main>
  );
}
