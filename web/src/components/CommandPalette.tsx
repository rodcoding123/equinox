import { useEffect, useState } from 'react';
import {
  Activity,
  Brain,
  Coins,
  Cpu,
  Layers,
  Search,
  Settings,
  Smartphone,
  Sparkles,
  Terminal,
  Workflow,
} from 'lucide-react';
import { HealthDrawer } from '../views/HealthView';
import { SettingsTab } from './StudioSettingsModal';

interface Props {
  open: boolean;
  onClose: () => void;
  onNavigate: (tab: 'now' | 'flow' | 'health') => void;
  onOpenHealthDrawer: (d: Exclude<HealthDrawer, null>) => void;
  onOpenSettings: (s: SettingsTab) => void;
}

export function CommandPalette({
  open,
  onClose,
  onNavigate,
  onOpenHealthDrawer,
  onOpenSettings,
}: Props) {
  const [query, setQuery] = useState('');

  useEffect(() => {
    if (open) setQuery('');
  }, [open]);

  if (!open) return null;

  const actions = [
    {
      id: 'now',
      label: 'Ir para Agora (Cockpit ao vivo)',
      hint: 'Visão principal',
      icon: Sparkles,
      run: () => onNavigate('now'),
    },
    {
      id: 'flow',
      label: 'Ir para Fluxo (Mapa, Partituras & Notas .md)',
      hint: 'Orquestração',
      icon: Workflow,
      run: () => onNavigate('flow'),
    },
    {
      id: 'health',
      label: 'Ir para Saúde (Qualidade & Economia)',
      hint: 'Insights',
      icon: Activity,
      run: () => onNavigate('health'),
    },
    {
      id: 'economics',
      label: 'Abrir Custos, ROI & Assinaturas ($)',
      hint: 'Financeiro',
      icon: Coins,
      run: () => {
        onNavigate('health');
        onOpenHealthDrawer('economics');
      },
    },
    {
      id: 'gateway',
      label: 'Conexões leves sob demanda (economizar Turno 0)',
      hint: 'Gateway',
      icon: Layers,
      run: () => {
        onNavigate('health');
        onOpenHealthDrawer('gateway');
      },
    },
    {
      id: 'filter',
      label: 'Testar modo enxuto no terminal',
      hint: 'Filtro CLI',
      icon: Terminal,
      run: () => {
        onNavigate('health');
        onOpenHealthDrawer('filter');
      },
    },
    {
      id: 'waterfall',
      label: 'Abrir Raio-X de conversas pesadas',
      hint: 'Waterfall',
      icon: Activity,
      run: () => {
        onNavigate('health');
        onOpenHealthDrawer('waterfall');
      },
    },
    {
      id: 'local',
      label: 'Modelos Locais, Joias Escondidas & Radar Hugging Face',
      hint: 'GPU Local',
      icon: Cpu,
      run: () => onOpenSettings('local'),
    },
    {
      id: 'memory',
      label: 'Abrir Memória Compartilhada',
      hint: 'Ajustes',
      icon: Brain,
      run: () => onOpenSettings('memory'),
    },
    {
      id: 'remote',
      label: 'Parear Celular via QR Code (Equinox Remote)',
      hint: 'PWA Mobile',
      icon: Smartphone,
      run: () => onOpenSettings('remote'),
    },
    {
      id: 'connections',
      label: 'Conexões, Hooks & Modo CLI-First',
      hint: 'Ajustes',
      icon: Settings,
      run: () => onOpenSettings('connections'),
    },
  ];

  const q = query.trim().toLowerCase();
  const filtered = q
    ? actions.filter(
        (a) => a.label.toLowerCase().includes(q) || a.hint.toLowerCase().includes(q)
      )
    : actions;

  return (
    <div className="st-backdrop center" onClick={onClose}>
      <div className="st-modal" onClick={(e) => e.stopPropagation()}>
        <div
          style={{
            display: 'flex',
            alignItems: 'center',
            gap: 10,
            padding: '13px 16px',
            borderBottom: '1px solid var(--eq-line)',
          }}
        >
          <Search size={15} color="var(--eq-ink-3)" />
          <input
            autoFocus
            style={{
              border: 'none',
              outline: 'none',
              flex: 1,
              fontSize: 14,
              fontFamily: 'inherit',
              background: 'transparent',
            }}
            placeholder="Ir para tela, ação ou ajuste…"
            value={query}
            onChange={(e) => setQuery(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === 'Escape') onClose();
              if (e.key === 'Enter' && filtered[0]) {
                filtered[0].run();
                onClose();
              }
            }}
          />
          <span className="mono" style={{ fontSize: 11, color: 'var(--eq-ink-3)' }}>ESC</span>
        </div>

        <div style={{ maxHeight: 340, overflowY: 'auto' }}>
          {filtered.map((a) => {
            const Icon = a.icon;
            return (
              <div
                key={a.id}
                className="st-row clickable"
                style={{ padding: '11px 16px' }}
                onClick={() => {
                  a.run();
                  onClose();
                }}
              >
                <div className="st-row-left">
                  <Icon size={14} color="var(--eq-ink-2)" />
                  <span style={{ fontSize: 13.5, fontWeight: 500 }}>{a.label}</span>
                </div>
                <span style={{ fontSize: 11.5, color: 'var(--eq-ink-3)' }}>{a.hint}</span>
              </div>
            );
          })}
          {filtered.length === 0 && (
            <div className="eq-empty" style={{ padding: 24 }}>Nenhum comando encontrado.</div>
          )}
        </div>
      </div>
    </div>
  );
}
