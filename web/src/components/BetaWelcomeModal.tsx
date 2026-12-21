import { useState } from 'react';
import { Check, Copy, Eye, EyeOff, ShieldCheck, Sparkles, X } from 'lucide-react';
import { api, TelemetryConfigView, TelemetryPreviewResponse } from '../api';
import type { ShowToastFn } from '../App';
import { useLocale } from '../i18n';
import { Overlay } from './Overlay';

interface Props {
  open: boolean;
  onComplete: (next: TelemetryConfigView) => void;
  onDismissOffline: () => void;
  onToast: ShowToastFn;
}

/**
 * First-run Glass-Box Welcome Modal:
 * Shown once on first launch (`!prompted_beta_consent && level === 'off'`).
 * Zero dark patterns, zero confirm-shaming — pairs radical MIT transparency with an inline
 * live JSON payload inspector so developers can verify 0 code/path/PII leaks before opting in.
 */
export function BetaWelcomeModal({ open, onComplete, onDismissOffline, onToast }: Props) {
  const { t } = useLocale();
  const [busy, setBusy] = useState<'beta_diagnostics' | 'benchmark' | 'off' | null>(null);
  const [previewOpen, setPreviewOpen] = useState(false);
  const [previewLoading, setPreviewLoading] = useState(false);
  const [preview, setPreview] = useState<TelemetryPreviewResponse | null>(null);

  async function chooseLevel(level: 'beta_diagnostics' | 'benchmark' | 'off') {
    setBusy(level);
    try {
      const next = await api.telemetryUpdateConfig({
        level,
        prompted_beta_consent: true,
      });
      if (level === 'off') {
        onDismissOffline();
        onToast(
          t(
            'Modo 100% offline mantido. Você pode mudar quando quiser em Ajustes → Privacidade & Beta.',
            'Kept 100% offline. You can change this anytime in Settings → Privacy & Beta.'
          )
        );
      } else {
        onComplete(next);
        onToast(
          level === 'beta_diagnostics'
            ? t(
                'Obrigado por ajudar no Beta! Diagnósticos anônimos ativados — inspecione ou desligue em Ajustes.',
                'Thank you for helping the Beta! Anonymous diagnostics enabled — inspect or turn off anytime in Settings.'
              )
            : t(
                'Obrigado! Benchmark empírico anônimo ativado — inspecione ou desligue em Ajustes.',
                'Thank you! Anonymous empirical benchmark enabled — inspect or turn off anytime in Settings.'
              )
        );
      }
    } catch (err) {
      onToast(err instanceof Error ? err.message : t('Falha ao salvar preferência.', 'Failed to save preference.'));
    } finally {
      setBusy(null);
    }
  }

  async function togglePreview() {
    if (previewOpen) {
      setPreviewOpen(false);
      return;
    }
    setPreviewOpen(true);
    if (preview) return;
    setPreviewLoading(true);
    try {
      const res = await api.telemetryPreview(true);
      setPreview(res);
    } catch (err) {
      onToast(err instanceof Error ? err.message : t('Não foi possível gerar o preview.', 'Failed to build preview.'));
      setPreviewOpen(false);
    } finally {
      setPreviewLoading(false);
    }
  }

  return (
    <Overlay
      open={open}
      onClose={() => {
        if (!busy) void chooseLevel('off');
      }}
      variant="modal"
      ariaLabel={t('Bem-vindo ao Equinox — Pacto Open-Source & Benchmark Empírico', 'Welcome to Equinox — Open-Source & Empirical Benchmark Pledge')}
      style={{ maxWidth: 640 }}
    >
      <div className="st-drawer-head" style={{ alignItems: 'flex-start' }}>
        <div style={{ display: 'flex', flexDirection: 'column', gap: 5 }}>
          <div style={{ display: 'inline-flex', alignItems: 'center', gap: 6, flexWrap: 'wrap' }}>
            <span className="eq-pill green" style={{ fontSize: 10.5 }}>
              <ShieldCheck size={11} aria-hidden="true" />
              {t('Open Source MIT · 100% Gratuito', 'MIT Open Source · 100% Free')}
            </span>
            <span className="eq-pill gray" style={{ fontSize: 10.5 }}>
              {t('Desligado por padrão', 'Off by default')}
            </span>
          </div>
          <h3 className="st-drawer-title" style={{ fontSize: 18, lineHeight: 1.25, marginTop: 2 }}>
            {t(
              'Um pedido honesto antes de começar',
              'One honest ask before you start'
            )}
          </h3>
        </div>
        <button
          type="button"
          className="st-icon-btn"
          aria-label={t('Continuar offline e fechar', 'Continue offline and close')}
          disabled={Boolean(busy)}
          onClick={() => void chooseLevel('off')}
        >
          <X size={14} />
        </button>
      </div>

      <div className="st-drawer-body" style={{ display: 'flex', flexDirection: 'column', gap: 14 }}>
        <p style={{ margin: 0, fontSize: 13.5, lineHeight: 1.55, color: 'var(--eq-ink-2)' }}>
          {t(
            'Benchmarks de IA hoje medem testes sintéticos contaminados, não código real. Como o Equinox é open-source e gratuito, ativar diagnósticos anônimos nos ajuda a calibrar GPUs reais como a sua e construir um benchmark empírico aberto (eqx-bench/v1) verificável por toda a comunidade.',
            'Today’s AI benchmarks measure contaminated synthetic toys, not real repositories. Because Equinox is MIT open-source and free for personal use, opting into anonymous diagnostics helps calibrate real GPUs like yours and build an open, verifiable empirical benchmark (eqx-bench/v1) for the entire community.'
          )}
        </p>

        {/* Transparent side-by-side contract */}
        <div
          style={{
            display: 'grid',
            gridTemplateColumns: 'repeat(auto-fit, minmax(230px, 1fr))',
            gap: 10,
          }}
        >
          <div
            style={{
              padding: '11px 13px',
              borderRadius: 10,
              background: 'var(--eq-subtle)',
              border: '1px solid var(--eq-line)',
              display: 'flex',
              flexDirection: 'column',
              gap: 6,
            }}
          >
            <div style={{ fontSize: 11.5, fontWeight: 600, color: 'var(--eq-green)', display: 'flex', alignItems: 'center', gap: 5 }}>
              <Check size={12} aria-hidden="true" />
              {t('O que é enviado (só números & enums)', 'What is shared (numbers & enums only)')}
            </div>
            <ul style={{ margin: 0, paddingLeft: 16, fontSize: 12, lineHeight: 1.48, color: 'var(--eq-ink-2)' }}>
              <li>{t('Hardware, OS, GPU, VRAM e carga p50/p95', 'Hardware, OS, GPU, VRAM & p50/p95 load')}</li>
              <li>{t('Modelo/quant, categoria, linguagem e complexidade', 'Model/quant, task category, language & level')}</li>
              <li>{t('Taxa de verificação real, rework, tok/s e ROI', 'Real verify pass, rework, tok/s & net ROI')}</li>
              <li>{t('Contagem de guards RAM/VRAM e erros categorizados', 'RAM/VRAM guard hits & categorized error codes')}</li>
            </ul>
          </div>

          <div
            style={{
              padding: '11px 13px',
              borderRadius: 10,
              background: 'var(--eq-subtle)',
              border: '1px solid var(--eq-line)',
              display: 'flex',
              flexDirection: 'column',
              gap: 6,
            }}
          >
            <div style={{ fontSize: 11.5, fontWeight: 600, color: 'var(--eq-red)', display: 'flex', alignItems: 'center', gap: 5 }}>
              <ShieldCheck size={12} aria-hidden="true" />
              {t('Bloqueado por código (nunca sai daqui)', 'Blocked in code (never leaves here)')}
            </div>
            <ul style={{ margin: 0, paddingLeft: 16, fontSize: 12, lineHeight: 1.48, color: 'var(--eq-ink-2)' }}>
              <li>{t('Zero código-fonte, diffs, prompts ou stdout', 'Zero source code, diffs, prompts, or stdout')}</li>
              <li>{t('Zero nomes de projetos, repos ou caminhos locais', 'Zero project/repo names or local file paths')}</li>
              <li>{t('Zero variáveis de ambiente, chaves ou e-mails', 'Zero env vars, API keys, tokens, or emails')}</li>
              <li>{t('Firewall anti-PII duplo (Rust local + servidor)', 'Dual fail-closed PII firewall (Rust + server)')}</li>
            </ul>
          </div>
        </div>

        {/* Inline Glass-Box live JSON inspector */}
        <div
          style={{
            borderRadius: 10,
            border: '1px solid var(--eq-line)',
            background: 'var(--eq-canvas)',
            overflow: 'hidden',
          }}
        >
          <div
            style={{
              padding: '9px 12px',
              display: 'flex',
              alignItems: 'center',
              justifyContent: 'space-between',
              gap: 8,
              flexWrap: 'wrap',
            }}
          >
            <button
              type="button"
              className="eq-btn ghost sm"
              onClick={() => void togglePreview()}
              style={{ paddingLeft: 4 }}
            >
              {previewOpen ? <EyeOff size={13} aria-hidden="true" /> : <Eye size={13} aria-hidden="true" />}
              {previewOpen
                ? t('Ocultar JSON da minha máquina', 'Hide my machine’s JSON')
                : t('Ver o JSON exato da minha máquina agora', 'Inspect my machine’s exact JSON right now')}
            </button>
            {preview && (
              <div style={{ display: 'inline-flex', alignItems: 'center', gap: 6 }}>
                <span className="eq-pill green" style={{ fontSize: 10 }}>
                  {t('Auditoria PII: OK', 'PII Audit: PASS')}
                </span>
                <span style={{ fontSize: 11, color: 'var(--eq-ink-3)' }}>
                  {(preview.payload_bytes / 1024).toFixed(1)} KB
                </span>
                <button
                  type="button"
                  className="st-icon-btn"
                  aria-label={t('Copiar JSON', 'Copy JSON')}
                  onClick={async () => {
                    try {
                      await navigator.clipboard.writeText(JSON.stringify(preview.payload, null, 2));
                      onToast(t('JSON copiado.', 'JSON copied.'));
                    } catch {
                      onToast(t('Não foi possível copiar.', 'Could not copy.'));
                    }
                  }}
                >
                  <Copy size={12} />
                </button>
              </div>
            )}
          </div>

          {previewOpen && (
            <div style={{ padding: '0 12px 12px' }}>
              {previewLoading ? (
                <div style={{ fontSize: 12, color: 'var(--eq-ink-3)', padding: '8px 0' }}>
                  {t('Montando preview sanitizado…', 'Building sanitized preview…')}
                </div>
              ) : preview ? (
                <pre
                  className="mono"
                  style={{
                    margin: 0,
                    padding: '10px 12px',
                    borderRadius: 8,
                    background: 'var(--eq-card)',
                    border: '1px solid var(--eq-line)',
                    fontSize: 11,
                    maxHeight: 155,
                    overflow: 'auto',
                    whiteSpace: 'pre-wrap',
                    wordBreak: 'break-word',
                    color: 'var(--eq-ink-2)',
                  }}
                >
                  {JSON.stringify(preview.payload, null, 2)}
                </pre>
              ) : null}
            </div>
          )}
        </div>
      </div>

      {/* Pinned respectful actions footer — always visible even while inspecting live JSON */}
      <div
        style={{
          padding: '14px 20px 16px',
          borderTop: '1px solid var(--eq-line)',
          background: 'var(--eq-card)',
          flexShrink: 0,
          display: 'flex',
          flexDirection: 'column',
          gap: 8,
        }}
      >
        <button
          type="button"
          className="eq-btn primary"
          disabled={Boolean(busy)}
          onClick={() => void chooseLevel('beta_diagnostics')}
          style={{ width: '100%', justifyContent: 'center', padding: '11px 14px', fontSize: 13.5 }}
        >
          <Sparkles size={14} aria-hidden="true" />
          {busy === 'beta_diagnostics'
            ? t('Ativando…', 'Enabling…')
            : t('Ajudar com Beta Diagnóstico & Benchmark (recomendado)', 'Help with Beta Diagnostics & Benchmark (recommended)')}
        </button>

        <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', gap: 8, flexWrap: 'wrap' }}>
          <button
            type="button"
            className="eq-btn soft sm"
            disabled={Boolean(busy)}
            onClick={() => void chooseLevel('benchmark')}
          >
            {busy === 'benchmark'
              ? t('Salvando…', 'Saving…')
              : t('Apenas Benchmark Empírico (só métricas)', 'Empirical Benchmark only (metrics only)')}
          </button>

          <button
            type="button"
            className="eq-btn ghost sm"
            disabled={Boolean(busy)}
            onClick={() => void chooseLevel('off')}
          >
            {t('Continuar 100% offline (desligado)', 'Continue 100% offline (off)')}
          </button>
        </div>

        <div style={{ fontSize: 11.5, color: 'var(--eq-ink-3)', textAlign: 'center', lineHeight: 1.4 }}>
          {t(
            'Você pode inspecionar cada envio, desligar com 1 clique ou resetar seu ID anônimo quando quiser em Ajustes → Privacidade & Beta.',
            'Inspect every payload, turn off with 1 click, or rotate your anonymous ID anytime in Settings → Privacy & Beta.'
          )}
        </div>
      </div>
    </Overlay>
  );
}
