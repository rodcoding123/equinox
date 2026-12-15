import { useCallback, useEffect, useState } from 'react';
import { api, OverviewPayload, SetupStatus } from './api';
import { OverviewView } from './views/OverviewView';
import { InsightsView } from './views/InsightsView';
import { ProvidersView } from './views/ProvidersView';
import { TasksHubView } from './views/TasksHubView';
import { BrainView } from './views/BrainView';

export type Tab = 'home' | 'insights' | 'ais' | 'tasks' | 'memory';

export default function App() {
  const [tab, setTab] = useState<Tab>('home');
  const [overview, setOverview] = useState<OverviewPayload | null>(null);
  const [setup, setSetup] = useState<SetupStatus | null>(null);
  const [refreshTick, setRefreshTick] = useState(0);
  const [toast, setToast] = useState<string | null>(null);

  const showToast = useCallback((msg: string) => {
    setToast(msg);
    setTimeout(() => {
      setToast((curr) => (curr === msg ? null : curr));
    }, 4200);
  }, []);

  const loadCore = useCallback(async () => {
    try {
      const [ov, st] = await Promise.all([api.overview(), api.setupStatus()]);
      setOverview(ov);
      setSetup(st);
    } catch {
      // daemon restarting
    }
  }, []);

  useEffect(() => {
    loadCore();
  }, [loadCore, refreshTick]);

  useEffect(() => {
    window.scrollTo({ top: 0, behavior: 'instant' as ScrollBehavior });
  }, [tab]);

  // Live SSE updates from Equinox
  useEffect(() => {
    const es = new EventSource('/api/events');
    es.onmessage = () => setRefreshTick((n) => n + 1);
    return () => es.close();
  }, []);

  const localReady = setup?.local_ready ?? overview?.engine.status === 'ready';
  const localStandby = !localReady && overview?.engine.status === 'idle_unloaded';
  const installing = setup?.install_job.state === 'running';

  return (
    <div>
      <header className="eq-nav-bar">
        <div className="eq-nav-inner">
          <div className="eq-logo" onClick={() => setTab('home')}>
            <div className="eq-logo-icon" aria-hidden="true" />
            <span className="eq-logo-name">Equinox</span>
          </div>

          <nav className="eq-tabs" aria-label="Navegação principal">
            <button
              className={`eq-tab ${tab === 'home' ? 'active' : ''}`}
              onClick={() => setTab('home')}
            >
              Início
            </button>
            <button
              className={`eq-tab ${tab === 'insights' ? 'active' : ''}`}
              onClick={() => setTab('insights')}
            >
              Insights
            </button>
            <button
              className={`eq-tab ${tab === 'ais' ? 'active' : ''}`}
              onClick={() => setTab('ais')}
            >
              Minhas IAs
            </button>
            <button
              className={`eq-tab ${tab === 'tasks' ? 'active' : ''}`}
              onClick={() => setTab('tasks')}
            >
              Tarefas
            </button>
            <button
              className={`eq-tab ${tab === 'memory' ? 'active' : ''}`}
              onClick={() => setTab('memory')}
            >
              Memória
            </button>
          </nav>

          <button
            className="eq-status-pill"
            onClick={() => setTab('ais')}
            title="Clique para gerenciar sua IA local"
          >
            <span
              className={`eq-dot ${localReady || localStandby ? 'green' : installing ? 'amber' : 'gray'}`}
            />
            {localReady
              ? 'IA Local ativa'
              : localStandby
                ? 'IA Local pronta'
                : installing
                  ? 'Baixando IA…'
                  : 'Ativar IA Local'}
          </button>
        </div>
      </header>

      <main className="eq-container">
        {tab === 'home' &&
          (overview && setup ? (
            <OverviewView
              overview={overview}
              setup={setup}
              onNavigate={setTab}
              onRefresh={() => setRefreshTick((n) => n + 1)}
              onToast={showToast}
            />
          ) : (
            <div className="eq-empty">Abrindo Equinox…</div>
          ))}

        {tab === 'insights' && (
          <InsightsView
            refreshTick={refreshTick}
            onToast={showToast}
          />
        )}

        {tab === 'ais' && (
          <ProvidersView
            setup={setup}
            refreshTick={refreshTick}
            onRefresh={() => setRefreshTick((n) => n + 1)}
            onToast={showToast}
          />
        )}

        {tab === 'tasks' && (
          <TasksHubView
            refreshTick={refreshTick}
            onRefresh={() => setRefreshTick((n) => n + 1)}
            onToast={showToast}
          />
        )}

        {tab === 'memory' && (
          <BrainView
            refreshTick={refreshTick}
            onToast={showToast}
          />
        )}
      </main>

      {toast && <div className="eq-toast">{toast}</div>}
    </div>
  );
}
