import { useEffect, useRef, useState } from 'react';
import { RefreshCw, Sparkles, X } from 'lucide-react';
import { api, OmbroSnapshot } from '../api';
import { useLocale } from '../i18n';

interface Props {
  refreshTick: number;
  onNavigateFlow: () => void;
  onToast: (msg: string) => void;
}

export function OmbroHud({ refreshTick, onNavigateFlow, onToast }: Props) {
  const { t } = useLocale();
  const [snap, setSnap] = useState<OmbroSnapshot | null>(null);
  const [open, setOpen] = useState(false);
  const [refreshing, setRefreshing] = useState(false);
  const fabRef = useRef<HTMLButtonElement | null>(null);
  const closeBtnRef = useRef<HTMLButtonElement | null>(null);

  useEffect(() => {
    api.ombroGet().then(setSnap).catch(() => {});
  }, [refreshTick]);

  useEffect(() => {
    if (!open) return;
    closeBtnRef.current?.focus();
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') {
        setOpen(false);
        fabRef.current?.focus();
      }
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [open]);

  async function handleGpuRefresh() {
    setRefreshing(true);
    try {
      const next = await api.ombroRefreshGpu();
      setSnap(next);
      onToast(
        next.used_local_gpu
          ? t(
              `Ombro atualizado via ${next.model_used ?? 'GPU local'}.`,
              `Ombro updated via ${next.model_used ?? 'local GPU'}.`
            )
          : t('Ombro atualizado.', 'Ombro updated.')
      );
    } catch (err) {
      onToast(err instanceof Error ? err.message : t('Erro ao atualizar Ombro.', 'Failed to refresh Ombro.'));
    } finally {
      setRefreshing(false);
    }
  }

  if (!snap) return null;

  const dotClass =
    snap.mood === 'attention' ? 'red' : snap.mood === 'working' ? 'blue' : 'green';

  const shortLabel =
    snap.needs_you_count > 0
      ? t(`${snap.needs_you_count} aguardando você`, `${snap.needs_you_count} waiting on you`)
      : snap.running_count > 0
        ? t(`${snap.running_count} trabalhando agora`, `${snap.running_count} working now`)
        : t('Tudo calmo', 'All calm');

  return (
    <div className="st-ombro-wrap">
      {open && (
        <div className="st-ombro-popover" role="dialog" aria-label="Equinox Ombro">
          <div
            style={{
              display: 'flex',
              alignItems: 'center',
              justifyContent: 'space-between',
              padding: '13px 16px',
              borderBottom: '1px solid var(--eq-line)',
            }}
          >
            <div style={{ display: 'flex', alignItems: 'center', gap: 8 }}>
              <span className={`eq-dot ${dotClass}`} />
              <strong style={{ fontSize: 13.5, letterSpacing: '-0.01em' }}>Ombro</strong>
              {snap.used_local_gpu && (
                <span className="eq-pill green" style={{ fontSize: 10.5 }}>
                  {snap.model_used ?? 'GPU local'}
                </span>
              )}
            </div>
            <div style={{ display: 'flex', alignItems: 'center', gap: 4 }}>
              <button
                className="st-icon-btn"
                style={{ width: 28, height: 28 }}
                onClick={handleGpuRefresh}
                disabled={refreshing}
                title={t('Resumir momento atual na GPU local ($0)', 'Summarize current status on local GPU ($0)')}
              >
                <RefreshCw size={13} className={refreshing ? 'spin' : ''} />
              </button>
              <button
                ref={closeBtnRef}
                className="st-icon-btn"
                style={{ width: 28, height: 28 }}
                onClick={() => {
                  setOpen(false);
                  fabRef.current?.focus();
                }}
                title={t('Fechar', 'Close')}
                aria-label={t('Fechar', 'Close')}
              >
                <X size={13} />
              </button>
            </div>
          </div>

          <div style={{ padding: '14px 16px', overflowY: 'auto' }}>
            <div style={{ fontSize: 13.5, fontWeight: 600, color: 'var(--eq-ink-1)', lineHeight: 1.35 }}>
              {t(snap.headline_pt, snap.headline_en || snap.headline_pt)}
            </div>
            <div style={{ fontSize: 12.5, color: 'var(--eq-ink-2)', marginTop: 6, lineHeight: 1.45 }}>
              {t(snap.suggested_next_pt, snap.suggested_next_en || snap.suggested_next_pt)}
            </div>

            {snap.items.length > 0 && (
              <div
                style={{
                  marginTop: 12,
                  borderTop: '1px solid var(--eq-line)',
                  paddingTop: 10,
                  display: 'flex',
                  flexDirection: 'column',
                  gap: 8,
                  maxHeight: 220,
                  overflowY: 'auto',
                }}
              >
                {snap.items.slice(0, 5).map((item) => (
                  <div
                    key={item.id}
                    style={{
                      display: 'flex',
                      alignItems: 'flex-start',
                      justifyContent: 'space-between',
                      gap: 10,
                      fontSize: 12.5,
                    }}
                  >
                    <div style={{ minWidth: 0 }}>
                      <div style={{ display: 'flex', alignItems: 'center', gap: 6, fontWeight: 500 }}>
                        <span
                          className={`eq-dot ${
                            item.state === 'needs_you'
                              ? 'red'
                              : item.state === 'running'
                                ? 'blue'
                                : item.state === 'inbox'
                                  ? 'amber'
                                  : 'green'
                          }`}
                        />
                        <span style={{ overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap' }}>
                          {t(item.title, item.title_en || item.title)}
                        </span>
                      </div>
                      <div style={{ fontSize: 11.5, color: 'var(--eq-ink-3)', marginLeft: 13 }}>
                        {t(item.detail, item.detail_en || item.detail)}
                      </div>
                    </div>
                    <span className="mono" style={{ fontSize: 11, color: 'var(--eq-ink-3)', flexShrink: 0 }}>
                      {t(item.age_label, item.age_label_en || item.age_label)}
                    </span>
                  </div>
                ))}
              </div>
            )}

            <div
              style={{
                display: 'flex',
                alignItems: 'center',
                justifyContent: 'space-between',
                marginTop: 14,
                paddingTop: 10,
                borderTop: '1px solid var(--eq-line)',
              }}
            >
              <span style={{ fontSize: 11.5, color: 'var(--eq-ink-3)' }}>
                {t('Mais livre:', 'Coolest:')}{' '}
                <strong style={{ color: 'var(--eq-ink-1)' }}>{snap.coolest_provider}</strong>
              </span>
              <button
                className="eq-btn soft sm"
                onClick={() => {
                  setOpen(false);
                  onNavigateFlow();
                }}
              >
                <Sparkles size={12} /> {t('Abrir Fluxo', 'Open Flow')}
              </button>
            </div>
          </div>
        </div>
      )}

      <button
        ref={fabRef}
        className="st-ombro-fab"
        onClick={() => setOpen((v) => !v)}
        title={`Ombro · ${shortLabel}`}
        aria-label={
          snap.unread_inbox_count > 0
            ? t(
                `Ombro · ${shortLabel} · ${snap.unread_inbox_count} recado(s) não lido(s)`,
                `Ombro · ${shortLabel} · ${snap.unread_inbox_count} unread message(s)`
              )
            : `Ombro · ${shortLabel}`
        }
        aria-expanded={open}
      >
        <span className={`eq-dot ${dotClass}`} />
        {snap.unread_inbox_count > 0 && (
          <span className="st-ombro-badge">{snap.unread_inbox_count}</span>
        )}
      </button>
    </div>
  );
}
