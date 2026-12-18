import { useEffect, useState } from 'react';
import {
  Activity,
  Brain,
  Coins,
  Cpu,
  Keyboard,
  Layers,
  Moon,
  Search,
  Settings,
  Smartphone,
  Sparkles,
  Sun,
  Terminal,
  Workflow,
} from 'lucide-react';
import { Overlay } from './Overlay';
import { useLocale } from '../i18n';
import { useTheme } from '../theme';
import { HealthDrawer } from '../views/HealthView';
import { SettingsTab } from './StudioSettingsModal';

interface Props {
  open: boolean;
  onClose: () => void;
  onNavigate: (tab: 'now' | 'flow' | 'health') => void;
  onOpenHealthDrawer: (d: Exclude<HealthDrawer, null>) => void;
  onOpenSettings: (s: SettingsTab) => void;
  onOpenShortcuts?: () => void;
  onRefreshBriefing?: () => void;
}

export function CommandPalette({
  open,
  onClose,
  onNavigate,
  onOpenHealthDrawer,
  onOpenSettings,
  onOpenShortcuts,
  onRefreshBriefing,
}: Props) {
  const { t } = useLocale();
  const { isDark, toggle: toggleTheme } = useTheme();
  const [query, setQuery] = useState('');
  const [activeIdx, setActiveIdx] = useState(0);

  useEffect(() => {
    if (open) {
      setQuery('');
      setActiveIdx(0);
    }
  }, [open]);

  useEffect(() => {
    setActiveIdx(0);
  }, [query]);

  if (!open) return null;

  const actions = [
    {
      id: 'now',
      label: t('Ir para Agora (Cockpit ao vivo)', 'Go to Now (Live cockpit)'),
      hint: t('Visão principal', 'Primary view'),
      icon: Sparkles,
      run: () => onNavigate('now'),
    },
    {
      id: 'flow',
      label: t('Ir para Fluxo (Mapa, Partituras & Notas .md)', 'Go to Flow (Map, Templates & Notes .md)'),
      hint: t('Orquestração', 'Orchestration'),
      icon: Workflow,
      run: () => onNavigate('flow'),
    },
    {
      id: 'health',
      label: t('Ir para Saúde (Qualidade & Economia)', 'Go to Health (Quality & Savings)'),
      hint: t('Insights', 'Insights'),
      icon: Activity,
      run: () => onNavigate('health'),
    },
    {
      id: 'economics',
      label: t('Abrir Custos, ROI & Assinaturas ($)', 'Open Economics, ROI & Subscriptions ($)'),
      hint: t('Financeiro', 'Economics'),
      icon: Coins,
      run: () => {
        onNavigate('health');
        onOpenHealthDrawer('economics');
      },
    },
    {
      id: 'gateway',
      label: t('Conexões leves sob demanda (economizar Turno 0)', 'On-demand lean connections (save Turn 0)'),
      hint: 'Gateway',
      icon: Layers,
      run: () => {
        onNavigate('health');
        onOpenHealthDrawer('gateway');
      },
    },
    {
      id: 'filter',
      label: t('Testar modo enxuto no terminal', 'Test lean terminal mode'),
      hint: t('Filtro CLI', 'CLI Filter'),
      icon: Terminal,
      run: () => {
        onNavigate('health');
        onOpenHealthDrawer('filter');
      },
    },
    {
      id: 'waterfall',
      label: t('Abrir Raio-X de conversas pesadas', 'Open heavy conversation X-Ray'),
      hint: 'Waterfall',
      icon: Activity,
      run: () => {
        onNavigate('health');
        onOpenHealthDrawer('waterfall');
      },
    },
    {
      id: 'local',
      label: t('Modelos Locais, Joias Escondidas & Radar Hugging Face', 'Local Models, Hidden Gems & Hugging Face Radar'),
      hint: t('GPU Local', 'Local GPU'),
      icon: Cpu,
      run: () => onOpenSettings('local'),
    },
    {
      id: 'memory',
      label: t('Abrir Memória Compartilhada', 'Open Shared Memory'),
      hint: t('Ajustes', 'Settings'),
      icon: Brain,
      run: () => onOpenSettings('memory'),
    },
    {
      id: 'remote',
      label: t('Parear Celular via QR Code (Equinox Remote)', 'Pair Mobile via QR Code (Equinox Remote)'),
      hint: 'PWA Mobile',
      icon: Smartphone,
      run: () => onOpenSettings('remote'),
    },
    {
      id: 'theme',
      label: isDark
        ? t('Mudar para modo Claro (Equinox Day)', 'Switch to Light mode (Equinox Day)')
        : t('Mudar para modo Escuro (Equinox Night)', 'Switch to Dark mode (Equinox Night)'),
      hint: t('Aparência', 'Theme'),
      icon: isDark ? Sun : Moon,
      run: () => toggleTheme(),
    },
    {
      id: 'connections',
      label: t('Conexões, Hooks & Modo CLI-First', 'Connections, Hooks & CLI-First Mode'),
      hint: t('Ajustes', 'Settings'),
      icon: Settings,
      run: () => onOpenSettings('connections'),
    },
    ...(onRefreshBriefing
      ? [
          {
            id: 'refresh-briefing',
            label: t('Atualizar resumos na GPU local', 'Refresh summaries on local GPU'),
            hint: t('Resumo', 'Briefing'),
            icon: Sparkles,
            run: () => onRefreshBriefing(),
          },
        ]
      : []),
    ...(onOpenShortcuts
      ? [
          {
            id: 'shortcuts',
            label: t('Ver atalhos de teclado', 'View keyboard shortcuts'),
            hint: '?',
            icon: Keyboard,
            run: () => onOpenShortcuts(),
          },
        ]
      : []),
  ];

  const q = query.trim().toLowerCase();
  const filtered = q
    ? actions.filter(
        (a) => a.label.toLowerCase().includes(q) || a.hint.toLowerCase().includes(q)
      )
    : actions;
  const clampedIdx = filtered.length > 0 ? Math.min(activeIdx, filtered.length - 1) : 0;
  const activeOptionId = filtered[clampedIdx] ? `eq-cmd-opt-${filtered[clampedIdx].id}` : undefined;

  // L12-04: Keep keyboard-selected option scrolled inside the 340px listbox viewport
  useEffect(() => {
    if (!open || !activeOptionId) return;
    document.getElementById(activeOptionId)?.scrollIntoView({ block: 'nearest' });
  }, [open, activeOptionId]);

  return (
    <Overlay
      open={open}
      onClose={onClose}
      variant="modal"
      ariaLabel={t('Paleta de comandos', 'Command palette')}
    >
        <div
          style={{
            display: 'flex',
            alignItems: 'center',
            gap: 10,
            padding: '13px 16px',
            borderBottom: '1px solid var(--eq-line)',
          }}
        >
          <Search size={15} color="var(--eq-ink-3)" aria-hidden="true" />
          <input
            data-autofocus
            role="combobox"
            aria-expanded={filtered.length > 0}
            aria-controls="eq-cmd-listbox"
            aria-autocomplete="list"
            aria-activedescendant={activeOptionId}
            aria-label={t('Buscar comando', 'Search command')}
            style={{
              border: 'none',
              outline: 'none',
              flex: 1,
              fontSize: 14,
              fontFamily: 'inherit',
              background: 'transparent',
              color: 'var(--eq-ink-1)',
            }}
            placeholder={t('Ir para tela, ação ou ajuste…', 'Jump to a screen, action, or setting…')}
            value={query}
            onChange={(e) => setQuery(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === 'Escape') {
                e.preventDefault();
                onClose();
              } else if (e.key === 'ArrowDown' && filtered.length > 0) {
                e.preventDefault();
                setActiveIdx((i) => (i + 1) % filtered.length);
              } else if (e.key === 'ArrowUp' && filtered.length > 0) {
                e.preventDefault();
                setActiveIdx((i) => (i - 1 + filtered.length) % filtered.length);
              } else if (e.key === 'Enter' && filtered[clampedIdx]) {
                e.preventDefault();
                filtered[clampedIdx].run();
                onClose();
              }
            }}
          />
          <span className="mono" style={{ fontSize: 11, color: 'var(--eq-ink-3)' }}>ESC</span>
        </div>

        <div
          id="eq-cmd-listbox"
          role="listbox"
          aria-label={t('Ações rápidas', 'Quick actions')}
          style={{ maxHeight: 340, overflowY: 'auto' }}
        >
          {filtered.map((a, idx) => {
            const Icon = a.icon;
            const isSelected = idx === clampedIdx;
            return (
              <div
                id={`eq-cmd-opt-${a.id}`}
                key={a.id}
                role="option"
                aria-selected={isSelected}
                className="st-row clickable"
                style={{
                  padding: '11px 16px',
                  background: isSelected ? 'var(--eq-subtle)' : undefined,
                }}
                onMouseEnter={() => setActiveIdx(idx)}
                onClick={() => {
                  a.run();
                  onClose();
                }}
              >
                <div className="st-row-left">
                  <Icon size={14} color="var(--eq-ink-2)" aria-hidden="true" />
                  <span style={{ fontSize: 13.5, fontWeight: 500 }}>{a.label}</span>
                </div>
                <span style={{ fontSize: 11.5, color: 'var(--eq-ink-3)' }}>{a.hint}</span>
              </div>
            );
          })}
          {filtered.length === 0 && (
            <div className="eq-empty" role="status" aria-live="polite" style={{ padding: 24 }}>
              {t('Nenhum comando encontrado.', 'No matching actions.')}
            </div>
          )}
        </div>
    </Overlay>
  );
}
