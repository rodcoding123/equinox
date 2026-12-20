import { useEffect, useMemo, useState } from 'react';
import {
  Activity,
  Brain,
  Coins,
  Cpu,
  FolderGit2,
  Gauge,
  Keyboard,
  Layers,
  Moon,
  Play,
  Radio,
  Search,
  Send,
  Settings,
  Smartphone,
  Sparkles,
  Sun,
  Terminal,
  Workflow,
  X,
} from 'lucide-react';
import type { AgoraSnapshot, LiveTopologySnapshot, WorkOrder } from '../api';
import { Overlay } from './Overlay';
import { useLocale } from '../i18n';
import {
  buildProjectCheckoutLabelMap,
  findProjectForSession,
  fuzzyScoreCommand,
  matchesProjectScope,
  normalizeRepoKey,
  ProjectScope,
  providerName,
  runDisplayTitle,
} from '../selectors';
import { useTheme } from '../theme';
import { HealthDrawer } from '../views/HealthView';
import { SettingsTab } from './StudioSettingsModal';

interface Props {
  open: boolean;
  onClose: () => void;
  agora: AgoraSnapshot | null;
  topology: LiveTopologySnapshot | null;
  recentRuns: WorkOrder[];
  projectScope: ProjectScope | null;
  onSelectProjectScope: (scope: ProjectScope | null) => void;
  onNavigate: (tab: 'now' | 'flow' | 'health') => void;
  onOpenFlowSub: (sub: 'map' | 'runs' | 'automations', runId?: string | null) => void;
  onOpenDispatch: () => void;
  onOpenHandoff: () => void;
  onOpenHealthDrawer: (d: Exclude<HealthDrawer, null>) => void;
  onOpenSettings: (s: SettingsTab) => void;
  onOpenShortcuts?: () => void;
  onRefreshBriefing?: () => void;
}

type CommandGroup = 'projects' | 'sessions' | 'runs' | 'actions';

interface CommandItem {
  id: string;
  group: CommandGroup;
  label: string;
  sub?: string;
  hint: string;
  keywords?: string;
  icon: typeof Sparkles;
  run: () => void;
}

export function CommandPalette({
  open,
  onClose,
  agora,
  topology,
  recentRuns,
  projectScope,
  onSelectProjectScope,
  onNavigate,
  onOpenFlowSub,
  onOpenDispatch,
  onOpenHandoff,
  onOpenHealthDrawer,
  onOpenSettings,
  onOpenShortcuts,
  onRefreshBriefing,
}: Props) {
  const { t, tn, locale } = useLocale();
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

  const allItems = useMemo<CommandItem[]>(() => {
    const items: CommandItem[] = [];

    // 1. Live Projects (scope switcher right inside Ctrl+K!)
    if (projectScope) {
      items.push({
        id: 'scope:clear',
        group: 'projects',
        label: t('Todos os projetos (limpar filtro)', 'All projects (clear project filter)'),
        sub: t(`Atualmente filtrado em ${projectScope.name}`, `Currently scoped to ${projectScope.name}`),
        hint: t('Escopo', 'Scope'),
        keywords: 'all projects clear scope filter reset todos projetos',
        icon: X,
        run: () => onSelectProjectScope(null),
      });
    }

    const projects = (agora?.projects ?? []).filter(
      (p) => p.project && p.project.toLowerCase() !== 'sessões gerais'
    );
    const projectLabelMap = buildProjectCheckoutLabelMap(
      projects.map((p) => ({
        key: p.project_key || p.repo_path || p.project,
        name: p.project,
        repoPath: p.repo_path ?? null,
      }))
    );
    // P1-05: Never truncate before fuzzy scoring — index ALL live projects, sessions, and runs!
    for (const p of projects) {
      const pKey = p.project_key || p.repo_path || p.project;
      const pLabel = projectLabelMap.get(pKey) ?? p.project;
      const activeCount = p.sessions.filter(
        (s) => s.state === 'working' || s.state === 'needs_attention'
      ).length;
      const isCurrent = projectScope?.key === pKey;
      items.push({
        id: `proj:${pKey}`,
        group: 'projects',
        label: pLabel,
        sub:
          activeCount > 0
            ? tn(activeCount, ['IA ativa', 'IAs ativas'], ['active AI', 'active AIs']) +
              (p.repo_path ? ` · ${p.repo_path}` : '')
            : p.repo_path || t('Projeto monitorado', 'Tracked project'),
        hint: isCurrent ? t('Ativo', 'Active') : t('Filtrar projeto', 'Scope project'),
        keywords: `project projeto ${p.project} ${pLabel} ${p.repo_path || ''}`,
        icon: FolderGit2,
        run: () => {
          onSelectProjectScope({
            key: pKey,
            name: p.project,
            repoPath: p.repo_path ?? null,
          });
          onNavigate('now');
        },
      });
    }

    // 2. Live Active Sessions (from topology providers — P1-02: exact session id -> canonical repo matching)
    const topoSessions = (topology?.providers ?? []).flatMap((pn) =>
      (pn.sessions ?? [])
        .filter((s) => s.state === 'working' || s.state === 'needs_attention')
        .map((s) => ({ ...s, providerId: pn.provider }))
    );
    for (const s of topoSessions) {
      const provLabel = providerName(s.providerId, locale);
      const matchedProj = findProjectForSession(projects, {
        id: s.id,
        repo_path: s.repo_path,
        project: s.project,
      });
      const matchedKey = matchedProj ? matchedProj.project_key || matchedProj.repo_path || matchedProj.project : '';
      const projLabel = (matchedKey && projectLabelMap.get(matchedKey)) || s.project;
      items.push({
        id: `sess:${s.id}`,
        group: 'sessions',
        label: `${provLabel} · ${projLabel}`,
        sub: s.activity_pt || (s.git_branch ? `branch ${s.git_branch}` : undefined),
        hint: s.state === 'working' ? t('Trabalhando', 'Working') : t('Atenção', 'Attention'),
        keywords: `session sessao ${provLabel} ${s.project} ${projLabel} ${s.repo_path || ''} ${s.activity_pt || ''} ${s.git_branch || ''}`,
        icon: Radio,
        run: () => {
          if (matchedProj) {
            onSelectProjectScope({
              key: matchedProj.project_key || matchedProj.repo_path || matchedProj.project,
              name: matchedProj.project,
              repoPath: matchedProj.repo_path ?? null,
            });
          }
          onOpenFlowSub('map');
        },
      });
    }

    // 3. Recent Runs (P1-06: align project scope if jumping to a run outside the current scope!)
    for (const wo of recentRuns) {
      const title = runDisplayTitle(wo);
      const repoTail = wo.repo_path ? wo.repo_path.replace(/\\/g, '/').split('/').pop() : '';
      const matchedProj = wo.repo_path
        ? projects.find((p) => normalizeRepoKey(p.repo_path) === normalizeRepoKey(wo.repo_path))
        : undefined;
      items.push({
        id: `run:${wo.id}`,
        group: 'runs',
        label: title,
        sub: `${repoTail ? `${repoTail} · ` : ''}${providerName(wo.assigned_engine, locale)} · ${wo.status}`,
        hint: t('Abrir execução', 'Open run'),
        keywords: `run work order execucao ${title} ${repoTail} ${wo.repo_path || ''} ${wo.status} ${wo.id}`,
        icon: Play,
        run: () => {
          if (projectScope && !matchesProjectScope({ repoPath: wo.repo_path }, projectScope)) {
            if (matchedProj) {
              onSelectProjectScope({
                key: matchedProj.project_key || matchedProj.repo_path || matchedProj.project,
                name: matchedProj.project,
                repoPath: matchedProj.repo_path ?? null,
              });
            } else {
              onSelectProjectScope(null);
            }
          }
          onOpenFlowSub('runs', wo.id);
        },
      });
    }

    // 4. Contextual Actions & Navigation (P2-03: 100% aligned with exact Studio UI labels!)
    items.push(
      {
        id: 'act:dispatch',
        group: 'actions',
        label: t('Despachar sessão', 'Dispatch session'),
        sub: t('Abrir tarefa direta no Antigravity, Codex, Claude ou GPU local', 'Launch a task directly on Antigravity, Codex, Claude, or Local GPU'),
        hint: t('Fluxo', 'Flow'),
        keywords: 'dispatch spawn open session launch abrir despachar sessao',
        icon: Send,
        run: () => onOpenDispatch(),
      },
      {
        id: 'act:handoff',
        group: 'actions',
        label: t('Passar o bastão', 'Hand off'),
        sub: t('Salvar contexto e continuar em outra IA sem perder ritmo', 'Save context and continue cleanly on another AI'),
        hint: t('Agora', 'Now'),
        keywords: 'handoff bastao pass continue switch ai another',
        icon: Sparkles,
        run: () => onOpenHandoff(),
      },
      {
        id: 'nav:now',
        group: 'actions',
        label: t('Ir para Agora', 'Go to Now'),
        sub: t('Ações urgentes, projetos e status das IAs', 'Urgent needs, projects board, and live AI status'),
        hint: '1',
        keywords: 'now agora home dashboard projects',
        icon: Sparkles,
        run: () => onNavigate('now'),
      },
      {
        id: 'nav:flow-map',
        group: 'actions',
        label: t('Ir para Fluxo — Mapa', 'Go to Flow — Map'),
        sub: t('Mapa ao vivo das IAs e missões', 'Live AI orchestration map and missions'),
        hint: '2',
        keywords: 'flow fluxo map mapa topology missions',
        icon: Workflow,
        run: () => onOpenFlowSub('map'),
      },
      {
        id: 'nav:flow-runs',
        group: 'actions',
        label: t('Ir para Fluxo — Execuções', 'Go to Flow — Runs'),
        sub: t('Fila da GPU local, diffs prontos para aplicar e histórico', 'Local GPU runs, ready-to-apply diffs, and history'),
        hint: t('Fluxo', 'Flow'),
        keywords: 'flow runs execucoes work orders gpu diffs apply',
        icon: Play,
        run: () => onOpenFlowSub('runs'),
      },
      {
        id: 'nav:flow-auto',
        group: 'actions',
        label: t('Ir para Fluxo — Automações', 'Go to Flow — Automations'),
        sub: t('Rotinas agendadas, logs e Watchdog proativo', 'Scheduled routines, run logs, and proactive Watchdog'),
        hint: t('Fluxo', 'Flow'),
        keywords: 'flow automations routines cron schedule watchdog relay',
        icon: Radio,
        run: () => onOpenFlowSub('automations'),
      },
      {
        id: 'nav:health-quality',
        group: 'actions',
        label: t('Ir para Saúde — Qualidade', 'Go to Health — Quality'),
        sub: t('Pontuação de qualidade, tendências e ferramentas', 'Quality score, trend charts, and tool usage'),
        hint: '3',
        keywords: 'health saude quality qualidade charts trends',
        icon: Activity,
        run: () => {
          onNavigate('health');
          onOpenHealthDrawer('quality');
        },
      },
      {
        id: 'nav:health-costs',
        group: 'actions',
        label: t('Ir para Saúde — Custos', 'Go to Health — Costs'),
        sub: t('Economia líquida, valor API e ROI das assinaturas', 'Net savings, API value, and subscription ROI'),
        hint: t('Saúde', 'Health'),
        keywords: 'health costs custos money savings economics roi billing',
        icon: Coins,
        run: () => {
          onNavigate('health');
          onOpenHealthDrawer('economics');
        },
      },
      {
        id: 'nav:health-limits',
        group: 'actions',
        label: t('Ir para Saúde — Limites', 'Go to Health — Limits'),
        sub: t('Limites semanais, sincronização e Curva Real', 'Weekly limits, calibration, and Real Curve'),
        hint: t('Saúde', 'Health'),
        keywords: 'health limits limites weekly quota adaptive curve',
        icon: Gauge,
        run: () => {
          onNavigate('health');
          onOpenHealthDrawer('adaptive');
        },
      },
      {
        id: 'act:gateway',
        group: 'actions',
        label: t('Carregar ferramentas só quando precisar', 'Load tools only when needed'),
        hint: t('Saúde', 'Health'),
        keywords: 'mcp gateway tools on demand lean',
        icon: Layers,
        run: () => {
          onNavigate('health');
          onOpenHealthDrawer('gateway');
        },
      },
      {
        id: 'act:filter',
        group: 'actions',
        label: t('Terminal mais enxuto', 'Quieter terminal output'),
        hint: t('Saúde', 'Health'),
        keywords: 'terminal cli filter noise quieter',
        icon: Terminal,
        run: () => {
          onNavigate('health');
          onOpenHealthDrawer('filter');
        },
      },
      {
        id: 'act:waterfall',
        group: 'actions',
        label: t('Conversas longas', 'Long conversations'),
        hint: t('Saúde', 'Health'),
        keywords: 'long conversations waterfall context bloat',
        icon: Activity,
        run: () => {
          onNavigate('health');
          onOpenHealthDrawer('waterfall');
        },
      },
      {
        id: 'act:memory',
        group: 'actions',
        label: t('Memória', 'Memory'),
        sub: t('Buscar, fixar e filtrar notas por projeto', 'Search, pin, and filter shared notes by project'),
        hint: t('Ajustes', 'Settings'),
        keywords: 'memory memoria shared notes notas brain decisions lessons open',
        icon: Brain,
        run: () => onOpenSettings('memory'),
      },
      {
        id: 'act:local',
        group: 'actions',
        label: t('GPU local', 'Local GPU'),
        sub: t('Modelos instalados, Magnitude e fila local', 'Installed models, Magnitude, and local queue'),
        hint: t('Ajustes', 'Settings'),
        keywords: 'local gpu models magnitude ollama qwen hugging face',
        icon: Cpu,
        run: () => onOpenSettings('local'),
      },
      {
        id: 'act:connections',
        group: 'actions',
        label: t('Suas IAs e economia', 'Your AIs & saving'),
        sub: t('Claude, Codex, Antigravity, ganchos e automação', 'Claude, Codex, Antigravity, hooks, and setup'),
        hint: t('Ajustes', 'Settings'),
        keywords: 'settings ajustes connections subscriptions hooks claude codex antigravity',
        icon: Settings,
        run: () => onOpenSettings('connections'),
      },
      {
        id: 'act:remote',
        group: 'actions',
        label: t('Celular', 'Phone'),
        sub: t('Pareamento por QR Code e PIN', 'QR Code and PIN pairing'),
        hint: t('Ajustes', 'Settings'),
        keywords: 'phone mobile qr remote pair celular',
        icon: Smartphone,
        run: () => onOpenSettings('remote'),
      },
      {
        id: 'act:theme',
        group: 'actions',
        label: isDark
          ? t('Mudar para modo Claro', 'Switch to Light mode')
          : t('Mudar para modo Escuro', 'Switch to Dark mode'),
        hint: t('Aparência', 'Appearance'),
        keywords: 'theme dark light appearance modo claro escuro',
        icon: isDark ? Sun : Moon,
        run: () => toggleTheme(),
      }
    );

    if (onRefreshBriefing) {
      items.push({
        id: 'act:refresh-briefing',
        group: 'actions',
        label: t('Atualizar resumos na GPU local', 'Refresh summaries on local GPU'),
        hint: t('Resumo', 'Briefing'),
        keywords: 'refresh summary briefing gpu local',
        icon: Sparkles,
        run: () => onRefreshBriefing(),
      });
    }
    if (onOpenShortcuts) {
      items.push({
        id: 'act:shortcuts',
        group: 'actions',
        label: t('Atalhos de teclado', 'Keyboard shortcuts'),
        hint: '?',
        keywords: 'keyboard shortcuts hotkeys atalhos',
        icon: Keyboard,
        run: () => onOpenShortcuts(),
      });
    }

    return items;
  }, [
    agora,
    topology,
    recentRuns,
    projectScope,
    isDark,
    locale,
    t,
    tn,
    onSelectProjectScope,
    onNavigate,
    onOpenFlowSub,
    onOpenDispatch,
    onOpenHandoff,
    onOpenHealthDrawer,
    onOpenSettings,
    onRefreshBriefing,
    onOpenShortcuts,
    toggleTheme,
  ]);

  const filtered = useMemo(() => {
    const q = query.trim();
    if (!q) {
      // Calm default view: top projects (max 4), active sessions (max 3), recent runs (max 3), top actions
      const proj = allItems.filter((i) => i.group === 'projects').slice(0, 5);
      const sess = allItems.filter((i) => i.group === 'sessions').slice(0, 3);
      const runs = allItems.filter((i) => i.group === 'runs').slice(0, 3);
      const acts = allItems.filter((i) => i.group === 'actions');
      return [...proj, ...sess, ...runs, ...acts];
    }
    return allItems
      .map((item) => ({
        item,
        score: fuzzyScoreCommand(q, item.label, item.sub, item.hint, item.keywords),
      }))
      .filter((x) => x.score > 0)
      .sort((a, b) => b.score - a.score)
      .slice(0, 24)
      .map((x) => x.item);
  }, [allItems, query]);

  const groupLabels: Record<CommandGroup, string> = {
    projects: t('Projetos', 'Projects'),
    sessions: t('Sessões ativas', 'Active sessions'),
    runs: t('Execuções recentes', 'Recent runs'),
    actions: t('Ações e navegação', 'Actions & navigation'),
  };

  // Preserve group headings while keeping flat keyboard index mapping
  const groupedSections = useMemo(() => {
    if (query.trim()) {
      // When searching, rank strictly by fuzzy score in one crisp list
      return [{ group: null as CommandGroup | null, items: filtered.map((item, idx) => ({ item, idx })) }];
    }
    const order: CommandGroup[] = ['projects', 'sessions', 'runs', 'actions'];
    const sections: Array<{ group: CommandGroup; items: Array<{ item: CommandItem; idx: number }> }> = [];
    let flatIdx = 0;
    for (const g of order) {
      const gItems = filtered.filter((x) => x.group === g);
      if (gItems.length > 0) {
        sections.push({
          group: g,
          items: gItems.map((item) => ({ item, idx: flatIdx++ })),
        });
      }
    }
    return sections;
  }, [filtered, query]);

  const orderedFlat = useMemo(
    () => groupedSections.flatMap((s) => s.items.map((x) => x.item)),
    [groupedSections]
  );

  const clampedIdx = orderedFlat.length > 0 ? Math.min(activeIdx, orderedFlat.length - 1) : 0;
  const activeOptionId = orderedFlat[clampedIdx] ? `eq-cmd-opt-${orderedFlat[clampedIdx].id}` : undefined;

  useEffect(() => {
    if (!open || !activeOptionId) return;
    document.getElementById(activeOptionId)?.scrollIntoView({ block: 'nearest' });
  }, [open, activeOptionId]);

  if (!open) return null;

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
          aria-expanded={orderedFlat.length > 0}
          aria-controls="eq-cmd-listbox"
          aria-autocomplete="list"
          aria-activedescendant={activeOptionId}
          aria-label={t('Buscar projeto, sessão, execução ou ação', 'Search projects, sessions, runs, or actions')}
          style={{
            border: 'none',
            outline: 'none',
            flex: 1,
            fontSize: 14,
            fontFamily: 'inherit',
            background: 'transparent',
            color: 'var(--eq-ink-1)',
          }}
          placeholder={t(
            'Buscar projeto, sessão, execução ou comando…',
            'Search projects, sessions, runs, or commands…'
          )}
          value={query}
          onChange={(e) => setQuery(e.target.value)}
          onKeyDown={(e) => {
            if (e.key === 'Escape') {
              e.preventDefault();
              onClose();
            } else if (e.key === 'ArrowDown' && orderedFlat.length > 0) {
              e.preventDefault();
              setActiveIdx((i) => (i + 1) % orderedFlat.length);
            } else if (e.key === 'ArrowUp' && orderedFlat.length > 0) {
              e.preventDefault();
              setActiveIdx((i) => (i - 1 + orderedFlat.length) % orderedFlat.length);
            } else if (e.key === 'Home' && orderedFlat.length > 0) {
              e.preventDefault();
              setActiveIdx(0);
            } else if (e.key === 'End' && orderedFlat.length > 0) {
              e.preventDefault();
              setActiveIdx(orderedFlat.length - 1);
            } else if (e.key === 'Enter' && orderedFlat[clampedIdx]) {
              e.preventDefault();
              orderedFlat[clampedIdx].run();
              onClose();
            }
          }}
        />
        <span className="mono" style={{ fontSize: 11, color: 'var(--eq-ink-3)' }}>ESC</span>
      </div>

      <div
        id="eq-cmd-listbox"
        role="listbox"
        aria-label={t('Resultados da busca', 'Search results')}
        style={{ maxHeight: 380, overflowY: 'auto' }}
      >
        {groupedSections.map((sec) => (
          <div key={sec.group ?? 'search'}>
            {sec.group && <div className="eq-cmd-group">{groupLabels[sec.group]}</div>}
            {sec.items.map(({ item, idx }) => {
              const Icon = item.icon;
              const isSelected = idx === clampedIdx;
              return (
                <div
                  id={`eq-cmd-opt-${item.id}`}
                  key={item.id}
                  role="option"
                  aria-selected={isSelected}
                  className="st-row clickable"
                  style={{
                    padding: '10px 16px',
                    background: isSelected ? 'var(--eq-subtle)' : undefined,
                  }}
                  onMouseEnter={() => setActiveIdx(idx)}
                  onClick={() => {
                    item.run();
                    onClose();
                  }}
                >
                  <div className="st-row-left" style={{ minWidth: 0, flex: 1 }}>
                    <Icon size={14} color="var(--eq-ink-2)" aria-hidden="true" style={{ flexShrink: 0 }} />
                    <div style={{ minWidth: 0 }}>
                      <div
                        style={{
                          fontSize: 13.5,
                          fontWeight: 500,
                          overflow: 'hidden',
                          textOverflow: 'ellipsis',
                          whiteSpace: 'nowrap',
                        }}
                      >
                        {item.label}
                      </div>
                      {item.sub && (
                        <div
                          style={{
                            fontSize: 11.5,
                            color: 'var(--eq-ink-3)',
                            overflow: 'hidden',
                            textOverflow: 'ellipsis',
                            whiteSpace: 'nowrap',
                          }}
                        >
                          {item.sub}
                        </div>
                      )}
                    </div>
                  </div>
                  <span style={{ fontSize: 11.5, color: 'var(--eq-ink-3)', flexShrink: 0 }}>
                    {item.hint}
                  </span>
                </div>
              );
            })}
          </div>
        ))}
        {orderedFlat.length === 0 && (
          <div className="eq-empty" role="status" aria-live="polite" style={{ padding: 24 }}>
            {t('Nenhum projeto, sessão ou comando encontrado.', 'No matching projects, sessions, or commands.')}
          </div>
        )}
      </div>
    </Overlay>
  );
}
