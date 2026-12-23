(() => {
  const state = {
    role: '',
    q: '',
    sort: 'pass',
    preset: 'smart',
    offloadPct: 35,
    seats: 3,
    stripeMode: 'test',
  };

  const PRESETS = {
    smart: { subUsd: 60, monthlyApiEquiv: 420 },
    hybrid: { subUsd: 140, monthlyApiEquiv: 960 },
    ultra: { subUsd: 600, monthlyApiEquiv: 3600 },
  };

  function el(tag, attrs = {}, children = []) {
    const node = document.createElement(tag);
    for (const [k, v] of Object.entries(attrs)) {
      if (k === 'className') node.className = v;
      else if (k === 'textContent') node.textContent = v;
      else node.setAttribute(k, v);
    }
    for (const child of children) {
      if (typeof child === 'string') node.appendChild(document.createTextNode(child));
      else if (child) node.appendChild(child);
    }
    return node;
  }

  function roleBadge(role) {
    if (role === 'dual') return el('span', { className: 'tag tag-emerald', textContent: 'Dual-Role' });
    if (role === 'compressor') return el('span', { className: 'tag tag-amber', textContent: 'Compressor' });
    return el('span', { className: 'tag tag-slate', textContent: 'Atomic Coder' });
  }

  function sourceBadge(src) {
    if (src === 'official_baseline') {
      return el('span', { className: 'tag tag-amber', textContent: 'Official Baseline' });
    }
    return el('span', { className: 'tag tag-emerald', textContent: 'Community Self-Reported' });
  }

  async function loadConfig() {
    try {
      const resp = await fetch('/api/config');
      if (!resp.ok) return;
      const cfg = await resp.json();
      state.stripeMode = cfg.stripe_mode || 'unconfigured';
      const versionPill = document.getElementById('version-pill');
      if (versionPill && cfg.version) {
        const shortVer = String(cfg.version).split('.').slice(0, 2).join('.');
        versionPill.textContent = `v${shortVer} · MIT`;
      }
      const footerPub = document.getElementById('footer-pubkey');
      if (footerPub && cfg.pubkey_sha256_prefix) footerPub.textContent = cfg.pubkey_sha256_prefix;
      const modeNote = document.getElementById('stripe-mode-note');
      const sandboxBanner = document.getElementById('sandbox-banner');
      if (cfg.stripe_mode === 'test') {
        if (modeNote) modeNote.textContent = 'Stripe Sandbox Checkout (live demo)';
        if (sandboxBanner) sandboxBanner.classList.remove('hidden');
      } else if (cfg.stripe_mode === 'live') {
        if (modeNote) modeNote.textContent = 'Stripe Checkout · Instant Delivery';
      }
    } catch {
      // Non-fatal
    }
  }

  async function loadBenchmarks() {
    const tbody = document.getElementById('lb-tbody');
    if (!tbody) return;
    const params = new URLSearchParams();
    if (state.role) params.set('role', state.role);
    if (state.q) params.set('q', state.q);
    if (state.sort) params.set('sort', state.sort);

    try {
      const resp = await fetch(`/api/benchmarks?${params.toString()}`);
      const data = await resp.json();
      if (!resp.ok || !data.ok) throw new Error(data.error || 'Failed to load');

      const summary = data.summary || {};
      const setText = (id, val) => {
        const node = document.getElementById(id);
        if (node) node.textContent = String(val ?? '—');
      };
      setText('kpi-runs', summary.total_runs ?? 0);
      setText('kpi-gpus', summary.unique_gpus ?? 0);
      setText('kpi-models', summary.unique_models ?? 0);

      tbody.replaceChildren();
      if (!data.rows || data.rows.length === 0) {
        tbody.appendChild(
          el('tr', {}, [
            el('td', {
              colspan: '7',
              className: 'empty-cell',
              textContent: 'No benchmark runs match this filter yet.',
            }),
          ])
        );
        return;
      }

      for (const row of data.rows) {
        const rate = Number(row.edit_pass_rate) || 0;
        const fillClass = rate >= 80 ? 'pass-fill' : rate >= 40 ? 'pass-fill mid' : 'pass-fill low';
        const fill = el('div', { className: fillClass });
        fill.style.width = `${Math.max(4, Math.min(100, rate))}%`;

        const tr = el('tr', {}, [
          el('td', {}, [
            el('div', { className: 'cell-main', textContent: row.gpu_name }),
            el('span', { className: 'cell-sub', textContent: `${row.vram_gb} GB · ${row.os}` }),
          ]),
          el('td', {}, [
            el('code', { className: 'cell-main', textContent: row.model_tag }),
            row.notes ? el('span', { className: 'cell-sub', textContent: row.notes }) : null,
          ]),
          el('td', {}, [roleBadge(row.role)]),
          el('td', {}, [
            el('div', { className: 'pass-bar-wrap' }, [
              el('div', { className: 'pass-bar' }, [fill]),
              el('strong', { textContent: `${rate.toFixed(0)}%` }),
            ]),
            el('span', {
              className: 'cell-sub',
              textContent: `${row.edit_tasks_passed}/${row.edit_tasks_total} verified tasks`,
            }),
          ]),
          el('td', {}, [
            el('strong', { textContent: `${Number(row.tok_per_sec).toFixed(1)} tok/s` }),
            el('span', { className: 'cell-sub', textContent: `${(Number(row.latency_ms) / 1000).toFixed(1)}s avg` }),
          ]),
          el('td', {}, [
            el('strong', { textContent: `${Number(row.vram_used_gb).toFixed(1)} GB` }),
            el('span', { className: 'cell-sub', textContent: `of ${row.vram_gb} GB` }),
          ]),
          el('td', {}, [
            sourceBadge(row.verified_source),
            el('span', { className: 'cell-sub', textContent: `v${row.equinox_version}` }),
          ]),
        ]);
        tbody.appendChild(tr);
      }
    } catch (err) {
      tbody.replaceChildren(
        el('tr', {}, [
          el('td', {
            colspan: '7',
            className: 'empty-cell',
            textContent: `Could not load leaderboard: ${err.message}`,
          }),
        ])
      );
    }
  }

  async function loadEmpiricalIndex() {
    const tbody = document.getElementById('emp-tbody');
    if (!tbody) return;
    const cat = document.getElementById('emp-cat')?.value || 'all';
    const lang = document.getElementById('emp-lang')?.value || 'all';
    const verify = document.getElementById('emp-verify')?.value || 'all';
    const includeLowN = document.getElementById('emp-low-n')?.checked ? '1' : '0';

    const params = new URLSearchParams();
    if (cat !== 'all') params.set('task_category', cat);
    if (lang !== 'all') params.set('language_family', lang);
    if (verify !== 'all') params.set('verification_tier', verify);
    params.set('include_low_n', includeLowN);

    try {
      const resp = await fetch(`/api/benchmarks/v1/index?${params.toString()}`);
      const data = await resp.json();
      if (!resp.ok || !data.ok) throw new Error(data.error || 'Failed to load');

      const s = data.summary || {};
      const m = data.methodology || {};
      const sumLine = document.getElementById('emp-summary-line');
      if (sumLine) {
        const installs = s.unique_installs ?? 0;
        const models = s.unique_models ?? 0;
        sumLine.textContent =
          `${s.total_observations ?? 0} applied observations · ${installs} ${installs === 1 ? 'machine' : 'machines'} · ${models} ${models === 1 ? 'model' : 'models'} · Wilson 95% CI · Quorum: N≥${m.quorum_min_observations ?? 30} across ≥${m.quorum_min_installs ?? 5} installs (daily cap ${m.daily_install_cap ?? 50}/install)`;
      }

      tbody.replaceChildren();
      if (!data.rows || data.rows.length === 0) {
        tbody.appendChild(
          el('tr', {}, [
            el('td', {
              colspan: '6',
              className: 'empty-cell',
              textContent:
                includeLowN === '1'
                  ? 'No opt-in eqx-bench/v1 observations ingested for this filter yet. Enable Glass-Box Telemetry in Equinox Settings -> Privacy & Beta to contribute.'
                  : 'No cells have reached official quorum (N≥30 across ≥5 installs) yet. Enable "Include early Beta samples" to inspect live early data.',
            }),
          ])
        );
      } else {
        for (const r of data.rows) {
          const rate = Number(r.first_pass_verified_rate) || 0;
          const fillClass = rate >= 75 ? 'pass-fill' : rate >= 45 ? 'pass-fill mid' : 'pass-fill low';
          const fill = el('div', { className: fillClass });
          fill.style.width = `${Math.max(4, Math.min(100, rate))}%`;

          const quorumBadge = el('span', {
            className: r.quorum_met ? 'tag tag-emerald' : 'tag tag-amber',
            textContent: r.quorum_met ? 'Verified Quorum' : 'Early Beta Sample',
          });
          const roiNum = Number(r.avg_net_roi_usd || 0);
          const roiLabel = `${roiNum >= 0 ? '+' : ''}$${roiNum.toFixed(3)}/run`;

          const tr = el('tr', {}, [
            el('td', {}, [
              el('code', { className: 'cell-main', textContent: `${r.model_canonical} (${r.quantization})` }),
              el('span', { className: 'cell-sub', textContent: `${r.engine_kind} · ${r.backend} · ${r.strong_verification_pct}% strong verify` }),
            ]),
            el('td', {}, [
              el('div', { className: 'cell-main', textContent: r.vram_bucket }),
              el('span', { className: 'cell-sub', textContent: `Q ${r.avg_quality_score}/100` }),
            ]),
            el('td', {}, [
              el('div', { className: 'pass-bar-wrap' }, [
                el('div', { className: 'pass-bar' }, [fill]),
                el('strong', { textContent: `${rate.toFixed(1)}%` }),
              ]),
              el('span', {
                className: 'cell-sub',
                textContent: `95% CI [${r.first_pass_ci95_low}%, ${r.first_pass_ci95_high}%]`,
              }),
            ]),
            el('td', {}, [
              el('strong', { textContent: `${r.applied_rate}% applied` }),
              el('span', { className: 'cell-sub', textContent: `${r.rework_rate}% rework` }),
            ]),
            el('td', {}, [
              el('strong', { textContent: roiLabel }),
              el('span', {
                className: 'cell-sub',
                textContent: `${r.median_tok_per_sec} tok/s · ${(Number(r.median_duration_ms) / 1000).toFixed(1)}s p50`,
              }),
            ]),
            el('td', {}, [
              quorumBadge,
              el('span', {
                className: 'cell-sub',
                textContent: `N=${r.n_observations} · ${r.n_distinct_installs} machine${r.n_distinct_installs === 1 ? '' : 's'}`,
              }),
            ]),
          ]);
          tbody.appendChild(tr);
        }
      }

      const fStrip = document.getElementById('emp-frontier-strip');
      if (fStrip) {
        if (data.frontier_providers && data.frontier_providers.length > 0) {
          const items = data.frontier_providers
            .map((p) => `${p.provider} (${p.model_canonical}): Q ${p.avg_quality_score}/100 · ${p.avg_cache_hit_pct}% cache · ${p.total_tasks} tasks`)
            .join('  |  ');
          fStrip.textContent = `Frontier telemetry rollups: ${items}`;
          fStrip.classList.remove('hidden');
        } else {
          fStrip.classList.add('hidden');
        }
      }
    } catch (err) {
      tbody.replaceChildren(
        el('tr', {}, [
          el('td', {
            colspan: '6',
            className: 'empty-cell',
            textContent: `Could not load empirical index: ${err.message}`,
          }),
        ])
      );
    }
  }

  function updateSimulator() {
    const p = PRESETS[state.preset] || PRESETS.smart;
    const pct = state.offloadPct;
    const apiSaved = Math.round((p.monthlyApiEquiv * pct) / 100);
    const paybackDays = Math.max(1, Math.ceil((39 / Math.max(1, apiSaved)) * 30));

    document.getElementById('offload-pct-label').textContent = `${pct}%`;
    document.getElementById('sim-sub-spend').textContent = `$${p.subUsd} / mo`;
    document.getElementById('sim-headroom').textContent = `~${pct}% workload`;
    document.getElementById('sim-api-saved').textContent = `~$${apiSaved.toLocaleString('en-US')} / mo (est.)`;
    document.getElementById('sim-payback').textContent =
      paybackDays <= 1 ? '< 24h (API-equiv.)' : `~${paybackDays}d (API-equiv.)`;
  }

  function updateCompanySeats(nextSeats) {
    state.seats = Math.max(1, Math.min(500, Math.trunc(Number(nextSeats) || 1)));
    const input = document.getElementById('company-seats');
    if (input) input.value = String(state.seats);
    const totalStr = `US$ ${(state.seats * 99).toLocaleString('en-US')}`;
    const totalEl = document.getElementById('company-total');
    const btnLabelEl = document.getElementById('company-btn-label');
    if (totalEl) totalEl.textContent = totalStr;
    if (btnLabelEl) btnLabelEl.textContent = `Buy Company License (${totalStr})`;
  }

  async function startCheckout(tier, btn) {
    const feedback = document.getElementById(`feedback-${tier}`);
    if (feedback) feedback.textContent = '';
    const labelTarget = tier === 'company' ? document.getElementById('company-btn-label') || btn : btn;
    const originalText = labelTarget.textContent;
    btn.disabled = true;
    labelTarget.textContent = 'Opening Stripe Checkout…';

    try {
      const attemptId =
        typeof crypto !== 'undefined' && typeof crypto.randomUUID === 'function'
          ? crypto.randomUUID().replace(/-/g, '')
          : `${Date.now()}`;
      const payload =
        tier === 'company'
          ? { tier: 'company', seats: state.seats, attempt_id: attemptId }
          : { tier: 'individual', seats: 1, attempt_id: attemptId };
      const resp = await fetch('/api/checkout', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify(payload),
      });
      const data = await resp.json();
      if (!resp.ok || !data.checkout_url) {
        throw new Error(data.error || 'Could not start Stripe Checkout');
      }
      window.location.assign(data.checkout_url);
    } catch (err) {
      if (feedback) feedback.textContent = err.message;
      btn.disabled = false;
      labelTarget.textContent = originalText;
      if (tier === 'company') updateCompanySeats(state.seats);
    }
  }

  const ONBOARD_MODES = {
    prompt: {
      cmd: 'Install https://equinox.outfight.studio (--mcp-only)',
      btn: 'Copy Prompt',
      note: 'Minimal-footprint start: registers ONLY the local Equinox MCP server (zero PreToolUse hooks, zero CLAUDE.md edits, Sigstore-attested binary or MIT source compile). Enable hooks later in Studio if you want.',
    },
    source: {
      cmd: 'git clone https://github.com/rodcoding123/equinox.git && cd equinox && npm --prefix web ci && npm --prefix web run build && cargo build --release --locked && ./target/release/equinox onboard',
      btn: 'Copy Command',
      note: '100% MIT source compile followed by a read-only dry-run preview (`equinox onboard`). Run `--apply` only after inspecting the planned edits.',
    },
    undo: {
      cmd: 'equinox uninstall --restore',
      btn: 'Copy Undo',
      note: 'Conflict-aware reversibility: surgically removes ONLY Equinox MCP entries, hooks, and protocol blocks while preserving post-install edits.',
    },
  };

  function bindEvents() {
    // 1-Prompt Zero-Friction Onboarding Tabs (full WAI-ARIA Tabs Pattern with Left/Right/Home/End keys)
    const tabBtns = Array.from(document.querySelectorAll('[data-onboard-tab]'));
    function activateOnboardTab(tabBtn, moveFocus) {
      const key = tabBtn.getAttribute('data-onboard-tab') || 'prompt';
      const cfg = ONBOARD_MODES[key] || ONBOARD_MODES.prompt;
      tabBtns.forEach((b) => {
        const isCur = b === tabBtn;
        b.classList.toggle('active', isCur);
        b.setAttribute('aria-selected', isCur ? 'true' : 'false');
        b.setAttribute('tabindex', isCur ? '0' : '-1');
      });
      const panelEl = document.getElementById('onboard-panel');
      if (panelEl && tabBtn.id) panelEl.setAttribute('aria-labelledby', tabBtn.id);
      const cmdEl = document.getElementById('hero-cmd');
      const noteEl = document.getElementById('onboard-note');
      const copyEl = document.querySelector('[data-copy-target="hero-cmd"]');
      if (cmdEl) cmdEl.textContent = cfg.cmd;
      if (noteEl) noteEl.textContent = cfg.note;
      if (copyEl) {
        copyEl.textContent = cfg.btn;
        copyEl.setAttribute('aria-label', cfg.btn);
      }
      if (moveFocus) tabBtn.focus();
    }
    tabBtns.forEach((tabBtn, idx) => {
      tabBtn.addEventListener('click', () => activateOnboardTab(tabBtn, false));
      tabBtn.addEventListener('keydown', (e) => {
        if (e.key === 'ArrowRight') {
          e.preventDefault();
          activateOnboardTab(tabBtns[(idx + 1) % tabBtns.length], true);
        } else if (e.key === 'ArrowLeft') {
          e.preventDefault();
          activateOnboardTab(tabBtns[(idx - 1 + tabBtns.length) % tabBtns.length], true);
        } else if (e.key === 'Home') {
          e.preventDefault();
          activateOnboardTab(tabBtns[0], true);
        } else if (e.key === 'End') {
          e.preventDefault();
          activateOnboardTab(tabBtns[tabBtns.length - 1], true);
        }
      });
    });

    // Copy buttons
    document.querySelectorAll('[data-copy-target]').forEach((btn) => {
      btn.addEventListener('click', async () => {
        const target = document.getElementById(btn.getAttribute('data-copy-target'));
        if (!target) return;
        try {
          await navigator.clipboard.writeText(target.textContent.trim());
          const prev = btn.textContent;
          btn.textContent = 'Copied!';
          setTimeout(() => {
            btn.textContent = prev;
          }, 1500);
        } catch {
          btn.textContent = 'Select & copy';
        }
      });
    });

    // Simulator presets + slider
    document.querySelectorAll('.preset-btn').forEach((btn) => {
      btn.addEventListener('click', () => {
        document.querySelectorAll('.preset-btn').forEach((b) => b.classList.remove('active'));
        btn.classList.add('active');
        state.preset = btn.getAttribute('data-preset') || 'smart';
        updateSimulator();
      });
    });
    const range = document.getElementById('offload-range');
    if (range) {
      range.addEventListener('input', () => {
        state.offloadPct = Number(range.value) || 35;
        updateSimulator();
      });
    }

    // Leaderboard controls
    document.querySelectorAll('.filter-pill').forEach((pill) => {
      pill.addEventListener('click', () => {
        document.querySelectorAll('.filter-pill').forEach((p) => p.classList.remove('active'));
        pill.classList.add('active');
        state.role = pill.getAttribute('data-role') || '';
        loadBenchmarks();
      });
    });

    let searchTimer = null;
    const searchInput = document.getElementById('lb-search');
    if (searchInput) {
      searchInput.addEventListener('input', () => {
        clearTimeout(searchTimer);
        searchTimer = setTimeout(() => {
          state.q = searchInput.value.trim();
          loadBenchmarks();
        }, 180);
      });
    }

    const sortSelect = document.getElementById('lb-sort');
    if (sortSelect) {
      sortSelect.addEventListener('change', () => {
        state.sort = sortSelect.value;
        loadBenchmarks();
      });
    }

    ['emp-cat', 'emp-lang', 'emp-verify', 'emp-low-n'].forEach((id) => {
      document.getElementById(id)?.addEventListener('change', () => loadEmpiricalIndex());
    });
    loadEmpiricalIndex();

    // Benchmark submission drawer
    const drawer = document.getElementById('submit-drawer');
    document.getElementById('toggle-submit-btn')?.addEventListener('click', () => {
      drawer?.classList.toggle('hidden');
    });
    document.getElementById('close-submit-btn')?.addEventListener('click', () => {
      drawer?.classList.add('hidden');
    });

    const benchForm = document.getElementById('bench-form');
    benchForm?.addEventListener('submit', async (ev) => {
      ev.preventDefault();
      const msg = document.getElementById('bench-form-msg');
      const submitBtn = document.getElementById('bench-submit-btn');
      if (msg) {
        msg.textContent = '';
        msg.classList.remove('error');
      }
      submitBtn.disabled = true;

      const fd = new FormData(benchForm);
      const body = {
        gpu_name: fd.get('gpu_name'),
        vram_gb: Number(fd.get('vram_gb')),
        os: fd.get('os'),
        model_tag: fd.get('model_tag'),
        role: fd.get('role'),
        edit_tasks_passed: Number(fd.get('edit_tasks_passed')),
        edit_tasks_total: Number(fd.get('edit_tasks_total')),
        tok_per_sec: Number(fd.get('tok_per_sec')),
        latency_ms: Number(fd.get('latency_ms')),
        vram_used_gb: Number(fd.get('vram_used_gb')),
        notes: fd.get('notes') || '',
      };

      try {
        const resp = await fetch('/api/benchmarks', {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify(body),
        });
        const data = await resp.json();
        if (!resp.ok) throw new Error(data.error || 'Submission failed');
        if (msg) msg.textContent = 'Published to live leaderboard!';
        benchForm.reset();
        loadBenchmarks();
      } catch (err) {
        if (msg) {
          msg.textContent = err.message;
          msg.classList.add('error');
        }
      } finally {
        submitBtn.disabled = false;
      }
    });

    // Seats stepper & Stripe Checkout buttons
    document.getElementById('seats-dec')?.addEventListener('click', () => updateCompanySeats(state.seats - 1));
    document.getElementById('seats-inc')?.addEventListener('click', () => updateCompanySeats(state.seats + 1));
    document.getElementById('company-seats')?.addEventListener('change', (ev) => {
      updateCompanySeats(ev.target.value);
    });

    document.querySelectorAll('.checkout-btn').forEach((btn) => {
      btn.addEventListener('click', () => {
        const tier = btn.getAttribute('data-tier');
        if (tier) startCheckout(tier, btn);
      });
    });
  }

  document.addEventListener('DOMContentLoaded', () => {
    bindEvents();
    updateSimulator();
    updateCompanySeats(3);
    loadConfig();
    loadBenchmarks();
  });
})();
