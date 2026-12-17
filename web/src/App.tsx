import { lazy, Suspense, useCallback, useEffect, useRef, useState } from 'react';
import { Check, Command, Copy, Globe, Keyboard, Moon, Settings, Smartphone, Sun, X } from 'lucide-react';
import {
  api,
  getRemoteToken,
  OverviewPayload,
  RemoteStatus,
  setRemoteToken,
  SetupStatus,
} from './api';
import { fetchCached, getCached, invalidateCachedPrefix, prefetchAllViews, prefetchTab } from './cache';
import { Overlay } from './components/Overlay';
import { hasActiveFocusTrap } from './hooks/useFocusTrap';
import { useLocale } from './i18n';
import { useTheme } from './theme';
import { NowView } from './views/NowView';
import type { HealthDrawer } from './views/HealthView';
import type { SettingsTab } from './components/StudioSettingsModal';

// Code-split secondary views & modals so initial Agora bundle stays lean (<200 KB raw, <65 KB gzipped!)
const FlowView = lazy(() => import('./views/FlowView').then((m) => ({ default: m.FlowView })));
const HealthView = lazy(() => import('./views/HealthView').then((m) => ({ default: m.HealthView })));
const OmbroHud = lazy(() => import('./components/OmbroHud').then((m) => ({ default: m.OmbroHud })));
const StudioSettingsModal = lazy(() =>
  import('./components/StudioSettingsModal').then((m) => ({ default: m.StudioSettingsModal }))
);
const CommandPalette = lazy(() =>
  import('./components/CommandPalette').then((m) => ({ default: m.CommandPalette }))
);

export type Tab = 'now' | 'flow' | 'health';

export default function App() {
  const { locale, toggle: toggleLocale, t } = useLocale();
  const { isDark, toggle: toggleTheme } = useTheme();
  const [tab, setTab] = useState<Tab>('now');
  const [overview, setOverview] = useState<OverviewPayload | null>(() => getCached('overview'));
  const [setup, setSetup] = useState<SetupStatus | null>(() => getCached('setup:status'));
  const [refreshTick, setRefreshTick] = useState(0);
  const [hudReady, setHudReady] = useState(false);
  const sseTimerRef = useRef<number | null>(null);
  const [toast, setToast] = useState<string | null>(null);

  // Sync browser tab title with active PT/EN locale
  useEffect(() => {
    document.title = locale === 'en' ? 'Equinox — Your AIs in sync' : 'Equinox — Suas IAs em sincronia';
  }, [locale]);

  // Defer secondary Ombro HUD chunk until browser idle after initial paint
  useEffect(() => {
    const id = window.setTimeout(() => setHudReady(true), 1200);
    return () => window.clearTimeout(id);
  }, []);

  const [settingsTab, setSettingsTab] = useState<SettingsTab | null>(null);
  const [cmdOpen, setCmdOpen] = useState(false);
  const [shortcutsOpen, setShortcutsOpen] = useState(false);
  const [qrOpen, setQrOpen] = useState(false);
  const [qrStatus, setQrStatus] = useState<RemoteStatus | null>(null);
  const [qrLoading, setQrLoading] = useState(false);
  const [qrCopied, setQrCopied] = useState(false);
  const [requestedHealthDrawer, setRequestedHealthDrawer] = useState<HealthDrawer>(null);

  const openQrPopover = useCallback(async () => {
    setQrOpen(true);
    setQrLoading(true);
    try {
      const st = await api.remoteStatus();
      setQrStatus(st);
    } catch {
      setQrStatus(null);
    } finally {
      setQrLoading(false);
    }
  }, []);

  // Mobile Remote PIN Pairing Gate
  const [needsPairing, setNeedsPairing] = useState(false);
  const [pairPin, setPairPin] = useState('');
  const [pairErr, setPairErr] = useState<string | null>(null);

  const showToast = useCallback((msg: string) => {
    setToast(msg);
    setTimeout(() => {
      setToast((curr) => (curr === msg ? null : curr));
    }, 3800);
  }, []);

  const loadCore = useCallback(async (force = false) => {
    try {
      const [ov, st] = await Promise.all([
        fetchCached('overview', () => api.overview(), { maxAgeMs: 12_000, force }),
        fetchCached('setup:status', () => api.setupStatus(), { maxAgeMs: 12_000, force }),
      ]);
      setOverview(ov);
      setSetup(st);
      setNeedsPairing(false);
    } catch {
      // handled by auth-required event if remote 401
    }
  }, []);

  // Auto-pair if phone scanned QR link `/?remote=1&pin=123456`
  useEffect(() => {
    const params = new URLSearchParams(window.location.search);
    const pinFromUrl = params.get('pin');
    if (pinFromUrl && /^\d{6}$/.test(pinFromUrl)) {
      api
        .remotePair(pinFromUrl)
        .then((res) => {
          setRemoteToken(res.token);
          window.history.replaceState({}, '', '/');
          setNeedsPairing(false);
          setRefreshTick((n) => n + 1);
        })
        .catch(() => {
          setPairPin(pinFromUrl);
          setNeedsPairing(true);
        });
    }
  }, []);

  useEffect(() => {
    const onAuthReq = () => setNeedsPairing(true);
    window.addEventListener('equinox:auth-required', onAuthReq);
    return () => window.removeEventListener('equinox:auth-required', onAuthReq);
  }, []);

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === 'k') {
        e.preventDefault();
        setCmdOpen((v) => !v);
        return;
      }
      if (e.key === 'Escape') {
        if (cmdOpen) setCmdOpen(false);
        else if (settingsTab) setSettingsTab(null);
        return;
      }
      // M10-05: Suspend global single-key navigation (`1`/`2`/`3`/`?`) whenever ANY modal/drawer/palette holds focus!
      const tag = (e.target as HTMLElement | null)?.tagName;
      const modalActive = cmdOpen || Boolean(settingsTab) || qrOpen || hasActiveFocusTrap();
      if (
        e.metaKey ||
        e.ctrlKey ||
        e.altKey ||
        tag === 'INPUT' ||
        tag === 'TEXTAREA' ||
        tag === 'SELECT' ||
        (e.target as HTMLElement | null)?.isContentEditable
      ) {
        return;
      }
      if (e.key === '?' && shortcutsOpen) {
        e.preventDefault();
        setShortcutsOpen(false);
        return;
      }
      if (modalActive) {
        return;
      }
      if (e.key === '1') setTab('now');
      else if (e.key === '2') setTab('flow');
      else if (e.key === '3') setTab('health');
      else if (e.key === '?') {
        e.preventDefault();
        setShortcutsOpen(true);
      }
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [cmdOpen, settingsTab, qrOpen, shortcutsOpen]);

  useEffect(() => {
    loadCore(refreshTick > 0);
    if (refreshTick === 0) {
      prefetchAllViews();
    }
  }, [loadCore, refreshTick]);

  useEffect(() => {
    window.scrollTo({ top: 0, behavior: 'instant' as ScrollBehavior });
  }, [tab]);

  useEffect(() => {
    const tok = getRemoteToken();
    const url = tok ? `/api/events?token=${encodeURIComponent(tok)}` : '/api/events';
    const es = new EventSource(url);
    es.onmessage = (ev) => {
      try {
        const msg = JSON.parse(ev.data) as { type?: string; data?: unknown };
        if (
          msg.type === 'arena_progress' ||
          msg.type === 'arena_finished' ||
          msg.type === 'arena_updated'
        ) {
          window.dispatchEvent(new CustomEvent('equinox:arena', { detail: msg }));
          window.dispatchEvent(new CustomEvent('equinox:flow', { detail: msg }));
          if (msg.type === 'arena_finished' || msg.type === 'arena_updated') {
            invalidateCachedPrefix('arena');
            invalidateCachedPrefix('topology');
          }
          return;
        }
        if (msg.type === 'economics_updated' || msg.type === 'adaptive_updated') {
          invalidateCachedPrefix('economics:');
          invalidateCachedPrefix('adaptive');
          invalidateCachedPrefix('topology');
        }
        if (msg.type === 'active_economy_updated') {
          invalidateCachedPrefix('topology');
          invalidateCachedPrefix('overview');
          window.dispatchEvent(new CustomEvent('equinox:flow', { detail: msg }));
        }
        if (msg.type === 'setup_updated') {
          const job = msg.data as SetupStatus['install_job'] | undefined;
          if (job && typeof job === 'object' && typeof job.state === 'string') {
            setSetup((prev) => (prev ? { ...prev, install_job: job } : prev));
            if (job.state === 'running') {
              // Apply streaming download progress in 0ms directly from SSE (never starve behind 1100ms debounce!)
              return;
            }
            if (job.state === 'done' || job.state === 'error') {
              invalidateCachedPrefix('setup:');
              invalidateCachedPrefix('models:');
              invalidateCachedPrefix('arena');
              invalidateCachedPrefix('profile:');
              invalidateCachedPrefix('topology');
              window.dispatchEvent(new CustomEvent('equinox:setup-done', { detail: job }));
              if (job.message) showToast(job.message);
              setRefreshTick((n) => n + 1);
              return;
            }
          }
          invalidateCachedPrefix('setup:');
          invalidateCachedPrefix('models:');
        }
        if (msg.type === 'models_intel_updated' || msg.type === 'profile_updated') {
          invalidateCachedPrefix('setup:');
          invalidateCachedPrefix('models:');
          invalidateCachedPrefix('profile:');
          invalidateCachedPrefix('agora');
          invalidateCachedPrefix('topology');
        }
        if (
          msg.type === 'work_order_step' ||
          msg.type === 'queue_updated' ||
          msg.type === 'work_order_updated' ||
          msg.type === 'lease_updated' ||
          msg.type === 'message_updated'
        ) {
          invalidateCachedPrefix('topology');
          window.dispatchEvent(new CustomEvent('equinox:flow', { detail: msg }));
          if (msg.type === 'work_order_step') {
            // High-frequency step ticks refresh the live Flow topology without reloading heavy analytics pages
            return;
          }
        }
      } catch {
        // non-JSON heartbeat
      }
      if (sseTimerRef.current) window.clearTimeout(sseTimerRef.current);
      sseTimerRef.current = window.setTimeout(() => {
        setRefreshTick((n) => n + 1);
      }, 1100);
    };
    return () => {
      if (sseTimerRef.current) window.clearTimeout(sseTimerRef.current);
      es.close();
    };
  }, [needsPairing]);

  async function handlePairSubmit(e: React.FormEvent) {
    e.preventDefault();
    setPairErr(null);
    try {
      const res = await api.remotePair(pairPin.trim());
      setRemoteToken(res.token);
      setNeedsPairing(false);
      setRefreshTick((n) => n + 1);
      showToast('Celular pareado com o Equinox.');
    } catch (err) {
      setPairErr(err instanceof Error ? err.message : 'PIN inválido.');
    }
  }

  if (needsPairing) {
    return (
      <div style={{ minHeight: '100vh', display: 'grid', placeItems: 'center', padding: 20 }}>
        <div
          className="st-modal"
          role="dialog"
          aria-modal="true"
          aria-label="Equinox Remote"
          style={{ maxWidth: 380 }}
        >
          <div className="st-drawer-head">
            <div className="st-brand">
              <div className="st-brand-mark" aria-hidden="true" />
              <span className="st-brand-name">Equinox Remote</span>
            </div>
          </div>
          <form onSubmit={handlePairSubmit} style={{ padding: 20, display: 'flex', flexDirection: 'column', gap: 12 }}>
            <div style={{ fontSize: 13.5, color: 'var(--eq-ink-2)' }}>
              {t('Digite o PIN de 6 dígitos exibido em ', 'Enter the 6-digit PIN shown in ')}
              <strong>{t('Ajustes → Celular (QR)', 'Settings → Mobile (QR)')}</strong>
              {t(' no seu computador.', ' on your computer.')}
            </div>
            <input
              className="eq-input mono"
              aria-label={t('PIN de pareamento de 6 dígitos', '6-digit pairing PIN')}
              style={{ fontSize: 22, textAlign: 'center', letterSpacing: '0.2em' }}
              placeholder="000000"
              maxLength={6}
              value={pairPin}
              onChange={(e) => setPairPin(e.target.value)}
              autoFocus
            />
            {pairErr && <div style={{ fontSize: 12.5, color: 'var(--eq-red)' }}>{pairErr}</div>}
            <button className="eq-btn primary" type="submit">{t('Conectar celular', 'Connect mobile')}</button>
          </form>
        </div>
      </div>
    );
  }

  const localReady = setup?.local_ready ?? overview?.engine.status === 'ready';
  const localStandby = !localReady && overview?.engine.status === 'idle_unloaded';
  const installing = setup?.install_job.state === 'running';

  return (
    <div>
      {/* Floating Maestri-Inspired Frosted Pill Topbar */}
      <div className="st-top-wrap">
        <header className="st-float-bar">
          <button
            type="button"
            className="st-brand"
            style={{ background: 'none', border: 'none', padding: '2px 4px', borderRadius: 8 }}
            onClick={() => setTab('now')}
            aria-label={t('Equinox — voltar para Agora', 'Equinox — return to Now')}
          >
            <div className="st-brand-mark" aria-hidden="true" />
            <span className="st-brand-name">Equinox</span>
          </button>

          <nav className="st-nav" aria-label={t('Navegação principal', 'Primary navigation')}>
            <button
              className={`st-nav-btn ${tab === 'now' ? 'active' : ''}`}
              onMouseEnter={() => prefetchTab('now')}
              onClick={() => setTab('now')}
            >
              {t('Agora', 'Now')}
            </button>
            <button
              className={`st-nav-btn ${tab === 'flow' ? 'active' : ''}`}
              onMouseEnter={() => prefetchTab('flow')}
              onClick={() => setTab('flow')}
            >
              {t('Fluxo', 'Flow')}
            </button>
            <button
              className={`st-nav-btn ${tab === 'health' ? 'active' : ''}`}
              onMouseEnter={() => prefetchTab('health')}
              onClick={() => setTab('health')}
            >
              {t('Saúde', 'Health')}
            </button>
          </nav>

          <div className="st-actions">
            <button
              className="st-icon-btn"
              onClick={toggleTheme}
              title={isDark ? t('Mudar para modo Claro (Equinox Day)', 'Switch to Light mode (Equinox Day)') : t('Mudar para modo Escuro (Equinox Night)', 'Switch to Dark mode (Equinox Night)')}
              aria-label={isDark ? t('Ativar modo claro', 'Switch to light mode') : t('Ativar modo escuro', 'Switch to dark mode')}
            >
              {isDark ? <Sun size={14} /> : <Moon size={14} />}
            </button>

            <button
              className="st-kbd-btn"
              onClick={toggleLocale}
              title={t('Switch interface to English', 'Mudar interface para Português')}
              aria-label="Toggle language"
            >
              <Globe size={12} /> {locale.toUpperCase()}
            </button>

            <button className="st-kbd-btn" onClick={() => setCmdOpen(true)} title={t('Atalhos rápidos (Ctrl+K)', 'Quick shortcuts (Ctrl+K)')}>
              <Command size={12} /> K
            </button>

            <button
              className="st-pill-btn"
              onClick={() => setSettingsTab('local')}
              title={t('Gerenciar GPU local e modelos', 'Manage local GPU & models')}
            >
              <span
                className={`eq-dot ${localReady || localStandby ? 'green' : installing ? 'amber' : 'gray'}`}
              />
              {localReady ? t('GPU ativa', 'GPU ready') : installing ? t('Baixando…', 'Downloading…') : t('GPU local', 'Local GPU')}
            </button>

            <button
              className="st-icon-btn st-qr-btn"
              onClick={openQrPopover}
              title={t('Parear celular via QR Code (Equinox Remote)', 'Pair mobile via QR Code (Equinox Remote)')}
              aria-label={t('Parear celular via QR Code', 'Pair mobile via QR Code')}
            >
              <Smartphone size={14} />
            </button>

            <button
              className="st-icon-btn"
              onClick={() => setSettingsTab('connections')}
              title={t('Ajustes (Conexões, Celular QR, Memória, Regras)', 'Settings (Connections, Mobile QR, Memory, Rules)')}
              aria-label={t('Ajustes', 'Settings')}
            >
              <Settings size={14} />
            </button>
          </div>
        </header>
      </div>

      {/* Main Content */}
      <main className="st-main">
        {tab === 'now' &&
          (overview && setup ? (
            <NowView
              overview={overview}
              setup={setup}
              refreshTick={refreshTick}
              onNavigate={setTab}
              onOpenSettings={(s) => setSettingsTab(s ?? 'connections')}
              onOpenHealthDrawer={(d) => setRequestedHealthDrawer(d)}
              onRefresh={() => setRefreshTick((n) => n + 1)}
              onToast={showToast}
            />
          ) : (
            <div className="eq-skeleton-stack" aria-busy="true" aria-label={t('Carregando Equinox…', 'Loading Equinox…')}>
              <div className="eq-skeleton" style={{ height: 42, width: '48%' }} />
              <div className="eq-skeleton" style={{ height: 84, width: '100%' }} />
              <div className="eq-skeleton" style={{ height: 220, width: '100%' }} />
            </div>
          ))}

        {tab === 'flow' && (
          <Suspense fallback={<div className="eq-skeleton-stack"><div className="eq-skeleton" style={{ height: 40, width: '36%' }} /><div className="eq-skeleton" style={{ height: 360, width: '100%' }} /></div>}>
            <FlowView
              refreshTick={refreshTick}
              onRefresh={() => setRefreshTick((n) => n + 1)}
              onToast={showToast}
            />
          </Suspense>
        )}

        {tab === 'health' && (
          <Suspense fallback={<div className="eq-skeleton-stack"><div className="eq-skeleton" style={{ height: 40, width: '36%' }} /><div className="eq-skeleton" style={{ height: 110, width: '100%' }} /><div className="eq-skeleton" style={{ height: 260, width: '100%' }} /></div>}>
            <HealthView
              refreshTick={refreshTick}
              requestedDrawer={requestedHealthDrawer}
              onClearRequestedDrawer={() => setRequestedHealthDrawer(null)}
              onToast={showToast}
            />
          </Suspense>
        )}
      </main>

      {/* Bottom-Left Floating Ombro Companion (deferred past initial paint, never overlaps right column!) */}
      {hudReady && (
        <Suspense fallback={null}>
          <OmbroHud
            refreshTick={refreshTick}
            onNavigateFlow={() => setTab('flow')}
            onToast={showToast}
          />
        </Suspense>
      )}

      {/* macOS-Style Preferences Modal Sheet */}
      {settingsTab && (
        <Suspense fallback={null}>
          <StudioSettingsModal
            initialTab={settingsTab}
            setup={setup}
            onClose={() => setSettingsTab(null)}
            onRefresh={() => setRefreshTick((n) => n + 1)}
            onToast={showToast}
          />
        </Suspense>
      )}

      {/* Spotlight Ctrl+K Command Palette */}
      {cmdOpen && (
        <Suspense fallback={null}>
          <CommandPalette
            open={cmdOpen}
            onClose={() => setCmdOpen(false)}
            onNavigate={setTab}
            onOpenHealthDrawer={(d) => setRequestedHealthDrawer(d)}
            onOpenSettings={(s) => setSettingsTab(s)}
            onOpenShortcuts={() => setShortcutsOpen(true)}
          />
        </Suspense>
      )}

      {/* 1-Click Topbar Mobile QR Pairing Popover */}
      <Overlay
        open={qrOpen}
        onClose={() => setQrOpen(false)}
        variant="modal"
        ariaLabel={t('Parear celular via QR Code', 'Pair mobile via QR Code')}
        style={{ maxWidth: 420 }}
      >
        <div className="st-drawer-head">
          <div style={{ display: 'flex', alignItems: 'center', gap: 8 }}>
            <Smartphone size={15} />
            <h3 className="st-drawer-title">{t('Equinox no celular', 'Equinox on mobile')}</h3>
          </div>
          <button className="st-icon-btn" aria-label={t('Fechar', 'Close')} onClick={() => setQrOpen(false)}>
            <X size={14} />
          </button>
        </div>
        <div style={{ padding: '18px 20px', display: 'flex', flexDirection: 'column', gap: 14 }}>
          {qrLoading && !qrStatus ? (
            <div className="eq-skeleton" style={{ height: 180, width: '100%' }} />
          ) : qrStatus ? (
            <>
              <div style={{ display: 'flex', gap: 16, alignItems: 'center', flexWrap: 'wrap' }}>
                <div
                  style={{
                    width: 152,
                    height: 152,
                    background: '#ffffff',
                    borderRadius: 12,
                    padding: 8,
                    border: '1px solid var(--eq-line-strong)',
                    display: 'grid',
                    placeItems: 'center',
                    flexShrink: 0,
                  }}
                  dangerouslySetInnerHTML={{ __html: qrStatus.qr_svg }}
                />
                <div style={{ flex: 1, minWidth: 160, display: 'flex', flexDirection: 'column', gap: 8 }}>
                  <div>
                    <div className="st-section-label">{t('PIN de pareamento', 'Pairing PIN')}</div>
                    <div className="mono" style={{ fontSize: 24, fontWeight: 700, letterSpacing: '0.14em', marginTop: 2 }}>
                      {qrStatus.pin}
                    </div>
                  </div>
                  <div style={{ fontSize: 12, color: 'var(--eq-ink-2)', wordBreak: 'break-all' }}>
                    <span className="mono">{qrStatus.preferred_url}</span>
                  </div>
                  <div style={{ display: 'flex', gap: 6, flexWrap: 'wrap' }}>
                    <button
                      className="st-btn sm"
                      onClick={() => {
                        navigator.clipboard?.writeText(qrStatus.pair_url || qrStatus.preferred_url);
                        setQrCopied(true);
                        showToast(t('Link de pareamento copiado!', 'Pairing link copied!'));
                        setTimeout(() => setQrCopied(false), 2000);
                      }}
                    >
                      {qrCopied ? <Check size={12} /> : <Copy size={12} />}
                      {qrCopied ? t('Copiado', 'Copied') : t('Copiar link', 'Copy link')}
                    </button>
                    <button
                      className="st-btn sm ghost"
                      onClick={() => {
                        setQrOpen(false);
                        setSettingsTab('remote');
                      }}
                    >
                      {t('Ajustes →', 'Settings →')}
                    </button>
                  </div>
                </div>
              </div>
              <p style={{ margin: 0, fontSize: 12, color: 'var(--eq-ink-3)', lineHeight: 1.5 }}>
                {qrStatus.enabled
                  ? t(
                      'Escaneie com a câmera do celular na mesma rede Wi-Fi ou Tailscale para acompanhar o Radar e aprovar entregas.',
                      'Scan with your phone camera on the same Wi-Fi or Tailscale network to monitor Attention items and approve runs.'
                    )
                  : t(
                      'Acesso remoto está pausado. Clique em Ajustes → para ativar o pareamento na rede local.',
                      'Remote access is paused. Click Settings → to enable LAN / Tailscale pairing.'
                    )}
              </p>
            </>
          ) : (
            <p style={{ margin: 0, fontSize: 13, color: 'var(--eq-ink-3)' }}>
              {t('Não foi possível ler o QR remoto agora.', 'Could not load remote QR status right now.')}
            </p>
          )}
        </div>
      </Overlay>

      {/* Keyboard Shortcuts Cheat Sheet (`?`) */}
      <Overlay
        open={shortcutsOpen}
        onClose={() => setShortcutsOpen(false)}
        variant="modal"
        ariaLabel={t('Atalhos de teclado', 'Keyboard shortcuts')}
        style={{ maxWidth: 420 }}
      >
        <div className="st-drawer-head">
          <div style={{ display: 'flex', alignItems: 'center', gap: 8 }}>
            <Keyboard size={15} />
            <h3 className="st-drawer-title">{t('Atalhos de teclado', 'Keyboard shortcuts')}</h3>
          </div>
          <button className="st-icon-btn" aria-label={t('Fechar', 'Close')} onClick={() => setShortcutsOpen(false)}>
            <X size={14} />
          </button>
        </div>
        <div style={{ padding: '14px 18px', display: 'flex', flexDirection: 'column', gap: 8 }}>
          {[
            ['⌘K / Ctrl+K', t('Abrir paleta de comandos', 'Open command palette')],
            ['1 · 2 · 3', t('Alternar Agora · Fluxo · Saúde', 'Switch Now · Flow · Health')],
            ['⌘↵ / Ctrl+↵', t('Enviar formulário (Perguntar, Bastão, Missão)', 'Submit form (Ask, Handoff, Dispatch)')],
            ['Esc', t('Fechar modal ou gaveta ativa', 'Close topmost modal or drawer')],
            ['?', t('Mostrar / ocultar estes atalhos', 'Toggle this cheat sheet')],
          ].map(([k, desc]) => (
            <div key={k} style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center', gap: 12, padding: '6px 0', borderBottom: '1px solid var(--eq-line)' }}>
              <span style={{ fontSize: 13, color: 'var(--eq-ink-2)' }}>{desc}</span>
              <kbd className="mono" style={{ fontSize: 11.5, padding: '2px 7px', borderRadius: 6, background: 'var(--eq-subtle)', border: '1px solid var(--eq-line-strong)', color: 'var(--eq-ink-1)', whiteSpace: 'nowrap' }}>
                {k}
              </kbd>
            </div>
          ))}
        </div>
      </Overlay>

      {toast && <div className="st-toast">{toast}</div>}
    </div>
  );
}
