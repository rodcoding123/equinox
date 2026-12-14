import { useEffect, useState } from 'react';
import {
  ChevronDown,
  ChevronRight,
  FolderSearch,
  Pin,
  Plus,
  Search,
  Sparkles,
  Trash2,
} from 'lucide-react';
import { api, MemoryItem } from '../api';

interface Props {
  refreshTick: number;
  onToast: (msg: string) => void;
}

const KIND_LABELS: Record<string, string> = {
  user_profile: 'Sobre você',
  project: 'Projeto',
  decision: 'Decisão',
  preference: 'Preferência',
  handoff: 'Resumo recente',
};

export function BrainView({ refreshTick, onToast }: Props) {
  const [items, setItems] = useState<MemoryItem[]>([]);
  const [query, setQuery] = useState('');
  const [showAdd, setShowAdd] = useState(false);
  const [showScan, setShowScan] = useState(false);
  const [scanPath, setScanPath] = useState('D:\\Dev');
  const [busy, setBusy] = useState<string | null>(null);
  const [showDigest, setShowDigest] = useState(false);
  const [digest, setDigest] = useState<{ markdown: string; approx_tokens: number } | null>(null);

  const [kind, setKind] = useState('preference');
  const [scope, setScope] = useState('global');
  const [title, setTitle] = useState('');
  const [content, setContent] = useState('');

  async function load(q?: string) {
    try {
      const res = await api.brainList({ q: (q ?? query).trim() || undefined });
      setItems(res.items);
    } catch {
      // ignore transient
    }
  }

  useEffect(() => {
    load();
  }, [refreshTick]);

  useEffect(() => {
    if (showDigest) {
      api.brainDigest(undefined, 'claude').then(setDigest).catch(() => {});
    }
  }, [showDigest, refreshTick]);

  async function handleCreate(e: React.FormEvent) {
    e.preventDefault();
    if (!title.trim() || !content.trim()) return;
    await api.brainCreate({
      kind,
      scope: scope.trim() || 'global',
      title: title.trim(),
      content: content.trim(),
      source_provider: 'user',
      tags: [],
      pinned: true,
    });
    setTitle('');
    setContent('');
    setShowAdd(false);
    onToast('Salvo! Todas as suas IAs já sabem disso agora.');
    await load();
  }

  async function handleConsolidate() {
    setBusy('consolidate');
    try {
      const res = await api.brainConsolidate();
      onToast(
        res.created.length > 0
          ? `Aprendizado local concluído: ${res.created.length} novas notas salvas grátis!`
          : 'Memória já está em dia — nada novo para consolidar.'
      );
      await load();
    } catch (err) {
      onToast(err instanceof Error ? err.message : 'IA local indisponível para aprender agora.');
    } finally {
      setBusy(null);
    }
  }

  async function handleScan(e: React.FormEvent) {
    e.preventDefault();
    if (!scanPath.trim()) return;
    setBusy('scan');
    try {
      const res = await api.brainScanRepos(scanPath.trim());
      onToast(`${res.scanned} projetos Git mapeados e compartilhados com suas IAs!`);
      setShowScan(false);
      await load();
    } catch (err) {
      onToast(err instanceof Error ? err.message : 'Pasta não encontrada.');
    } finally {
      setBusy(null);
    }
  }

  return (
    <div>
      <div className="eq-hero">
        <div>
          <h1 className="eq-title">Memória Compartilhada</h1>
          <p className="eq-subtitle">
            O que você anota ou detecta aqui é lido automaticamente pelo Claude, Codex, Gemini e sua
            IA local.
          </p>
        </div>
        <div style={{ display: 'flex', gap: 8, flexWrap: 'wrap' }}>
          <button
            className="eq-btn"
            disabled={busy === 'consolidate'}
            onClick={handleConsolidate}
            title="Usa sua IA local (custo zero) para aprender padrões das tarefas recentes"
          >
            <Sparkles size={14} /> {busy === 'consolidate' ? 'Aprendendo…' : 'Aprender do histórico'}
          </button>
          <button className="eq-btn" onClick={() => setShowScan((v) => !v)}>
            <FolderSearch size={14} /> Detectar projetos
          </button>
          <button className="eq-btn primary" onClick={() => setShowAdd((v) => !v)}>
            <Plus size={15} /> Nova nota
          </button>
        </div>
      </div>

      {showScan && (
        <form onSubmit={handleScan} className="eq-card">
          <h2 className="eq-section-title" style={{ marginBottom: 4 }}>
            Mapear seus projetos automaticamente
          </h2>
          <p className="eq-section-desc" style={{ marginBottom: 14 }}>
            O Equinox lê apenas nome da pasta, branch atual e os 3 últimos commits para que todas as
            IAs conheçam seus repositórios.
          </p>
          <div style={{ display: 'flex', gap: 10 }}>
            <input
              className="eq-input mono"
              value={scanPath}
              onChange={(e) => setScanPath(e.target.value)}
              placeholder="Ex: D:\Dev"
              required
            />
            <button type="submit" className="eq-btn primary" disabled={busy === 'scan'}>
              {busy === 'scan' ? 'Mapeando…' : 'Mapear'}
            </button>
          </div>
        </form>
      )}

      {showAdd && (
        <form onSubmit={handleCreate} className="eq-card">
          <h2 className="eq-section-title" style={{ marginBottom: 14 }}>
            Ensinar algo às suas IAs
          </h2>
          <div className="eq-field">
            <label className="eq-label">Categoria</label>
            <div className="eq-seg">
              {Object.entries(KIND_LABELS).map(([k, label]) => (
                <button
                  key={k}
                  type="button"
                  className={`eq-seg-btn ${kind === k ? 'active' : ''}`}
                  onClick={() => setKind(k)}
                >
                  {label}
                </button>
              ))}
            </div>
          </div>
          <div className="eq-grid-2">
            <div className="eq-field">
              <label className="eq-label">Título</label>
              <input
                className="eq-input"
                placeholder="Ex: Sempre responda em português direto ao ponto"
                value={title}
                onChange={(e) => setTitle(e.target.value)}
                required
              />
            </div>
            <div className="eq-field">
              <label className="eq-label">Projeto (ou deixe global)</label>
              <input
                className="eq-input"
                value={scope}
                onChange={(e) => setScope(e.target.value)}
              />
            </div>
          </div>
          <div className="eq-field">
            <label className="eq-label">Detalhes</label>
            <textarea
              className="eq-textarea"
              placeholder="Escreva como se estivesse explicando para um assistente novo..."
              value={content}
              onChange={(e) => setContent(e.target.value)}
              required
            />
          </div>
          <div style={{ display: 'flex', justifyContent: 'flex-end', gap: 8 }}>
            <button type="button" className="eq-btn soft" onClick={() => setShowAdd(false)}>
              Cancelar
            </button>
            <button type="submit" className="eq-btn primary">
              Salvar na memória
            </button>
          </div>
        </form>
      )}

      {/* Spotlight Search */}
      <form
        onSubmit={(e) => {
          e.preventDefault();
          load(query);
        }}
        style={{ display: 'flex', gap: 10, marginBottom: 18 }}
      >
        <input
          className="eq-input"
          style={{ background: 'var(--eq-card)', border: '1px solid var(--eq-line)' }}
          placeholder="Buscar nas suas notas e projetos..."
          value={query}
          onChange={(e) => setQuery(e.target.value)}
        />
        <button type="submit" className="eq-btn">
          <Search size={14} /> Buscar
        </button>
      </form>

      {/* Apple Notes Cards */}
      {items.length === 0 ? (
        <div className="eq-card eq-empty">Nenhuma nota encontrada.</div>
      ) : (
        items.map((m) => (
          <div key={m.id} className="eq-card" style={{ padding: '18px 22px' }}>
            <div className="eq-card-head" style={{ marginBottom: 8 }}>
              <div style={{ display: 'flex', alignItems: 'center', gap: 8, flexWrap: 'wrap' }}>
                <span className="eq-row-name" style={{ fontSize: 15 }}>
                  {m.title}
                </span>
                <span className={`eq-pill ${m.pinned ? 'blue' : 'gray'}`}>
                  {KIND_LABELS[m.kind] || m.kind}
                </span>
                {m.scope !== 'global' && <span className="eq-pill gray">{m.scope}</span>}
              </div>
              <div style={{ display: 'flex', gap: 6 }}>
                <button
                  className={`eq-btn sm ${m.pinned ? 'green' : 'soft'}`}
                  onClick={async () => {
                    await api.brainPin(m.id, !m.pinned);
                    await load();
                  }}
                  title={m.pinned ? 'Fixada sempre no contexto' : 'Fixar nota'}
                >
                  <Pin size={13} />
                </button>
                <button
                  className="eq-btn danger sm"
                  onClick={async () => {
                    await api.brainDelete(m.id);
                    onToast('Nota apagada.');
                    await load();
                  }}
                  title="Apagar"
                >
                  <Trash2 size={13} />
                </button>
              </div>
            </div>
            <p style={{ margin: 0, color: 'var(--eq-ink-2)', whiteSpace: 'pre-wrap' }}>{m.content}</p>
          </div>
        ))
      )}

      {/* Optional developer disclosure + Backup Export */}
      <div
        style={{
          display: 'flex',
          alignItems: 'center',
          justifyContent: 'space-between',
          gap: 12,
          flexWrap: 'wrap',
        }}
      >
        <button
          type="button"
          className="eq-disclosure-btn"
          onClick={() => setShowDigest((v) => !v)}
        >
          {showDigest ? <ChevronDown size={16} /> : <ChevronRight size={16} />}
          Ver exatamente o resumo enviado às IAs
        </button>
        <a
          href="/api/backup/export"
          download="equinox-backup.json"
          className="eq-btn soft sm"
          style={{ textDecoration: 'none' }}
        >
          Exportar backup (JSON)
        </a>
      </div>
      {showDigest && digest && (
        <div className="eq-card" style={{ marginTop: 10 }}>
          <div style={{ marginBottom: 8, fontSize: 12.5, color: 'var(--eq-ink-3)' }}>
            Tamanho compacto: ~{digest.approx_tokens} tokens
          </div>
          <div className="eq-output-box mono" style={{ fontSize: 12 }}>
            {digest.markdown}
          </div>
        </div>
      )}
    </div>
  );
}
