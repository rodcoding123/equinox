# Equinox v1.0.0 — Suas IAs trabalhando juntas

**Equinox** é um hub universal, leve (~7.5 MB binário único, ~25 MB RAM) e cross-platform (Windows, macOS, Linux) que conecta suas assinaturas frontier (**Claude Code**, **Codex**, **Gemini / Antigravity**) com uma **IA local gratuita no seu computador** (`Ollama`, `LM Studio` ou `llama-server` CUDA/Metal gerenciado sob demanda).

## O que o Equinox faz

1. **Setup em 1 clique (sem terminal):**
   - Conecta automaticamente **Claude**, **Codex** e **Antigravity/Gemini** via MCP (com backup automático das configs).
   - Opcionalmente sincroniza 3 regras curtas (`CLAUDE.md`, `AGENTS.md`, `GEMINI.md`) ensinando suas IAs a puxar contexto compartilhado e delegar execução granular pro seu PC.
   - Detecta seu hardware (GPU VRAM / Apple Silicon Unified RAM / CPU) e recomenda os melhores modelos locais com barras reais de benchmark (`SWE-bench`, `LiveCodeBench`, `BFCL`, `MMLU-Pro`) e instalação em 1 clique — incluindo download automático do `llama-server` CUDA + `Qwen4-35B-A3B-Fable-5` + tabela Engram/PLE com reserva automática de 2 GB de VRAM (`-fitt 2048`) e descarga automática quando ocioso.
2. **Chat Inteligente com Roteador Automático:**
   - Modo **Automático** tenta resolver tarefas corriqueiras grátis no seu PC (`\$0`) e escala para sua assinatura apenas quando a tarefa realmente exige.
3. **Harness² — Delegação de Código Local (`equinox_offload_task`):**
   - Claude/Codex/Gemini planejam e despacham *Work Orders* via MCP. O Equinox cria um **git worktree isolado**, executa o loop de edição e verificação no modelo local e devolve apenas o resumo + `git diff` + resultado dos testes.
4. **Memória Compartilhada Adaptativa (SQLite + FTS5):**
   - Notas compartilhadas estilo Apple Notes, **Detectar projetos** (mapeia repositórios Git, branch, stack e últimos commits), **Aprender do histórico** (consolidação local estilo Hermes a custo `\$0`) e exportação completa em JSON.
5. **Rotinas Automáticas Unificadas (`T0 / T1 / T2 / T3`):**
   - Importa rotinas existentes do Claude (`~/.claude/scheduled-tasks`) e do Codex (`~/.codex/automations`), com editor inline, switch liga/desliga, notificações nativas do SO (silenciosas quando saudável em `failed_only`) e escalonamento automático.

## Comandos CLI

```bash
equinox serve --open      # Inicia (ou foca se já estiver rodando) e abre no navegador
equinox status            # Hardware, VRAM, provedores e métricas
equinox doctor            # Auto-diagnóstico completo do ambiente
equinox install-shortcut  # Cria atalho silencioso (Área de Trabalho e Menu Iniciar)
equinox import-tasks      # Importa rotinas do Claude e Codex (pausadas por segurança)
equinox mcp               # Ponte MCP stdio (usada por Codex / Gemini / Claude)
equinox bootstrap-qwen4   # Imprime plano manual detalhado de Qwen4 + PLE
```

## Compilar do zero

```bash
npm --prefix web install
npm --prefix web run build
cargo test
cargo build --release
```
