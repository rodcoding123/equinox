(() => {
  const html = document.documentElement;
  const RM = matchMedia('(prefers-reduced-motion: reduce)');

  /* ── Meridian switch: Day · Equinox · Night ───────────────────────── */
  const radios = [...document.querySelectorAll('.mswitch input')];
  const ORDER = { day: 0, equinox: 1, night: 2 };
  const syncMode = (m) => radios.forEach((r) => { r.checked = r.value === m; });
  let wipeId = 0;

  function setMode(next) {
    const prev = html.dataset.mode || 'equinox';
    if (prev === next) return;
    const apply = () => {
      html.dataset.mode = next;
      syncMode(next);
      try {
        localStorage.setItem('equinox-mode', next);
      } catch {
        // Ignore storage error
      }
    };
    if (RM.matches || !document.startViewTransition) return apply();
    const toNight = ORDER[next] > ORDER[prev];
    const id = ++wipeId;
    const split = innerWidth > 860 && scrollY < innerHeight * 0.5;
    const edge = (pct) => (toNight ? `inset(0 0 0 ${pct}%)` : `inset(0 ${pct}% 0 0)`);
    html.style.setProperty('--wipe-from', edge(split && prev === 'equinox' ? 50 : 100));
    html.style.setProperty('--wipe-to', edge(split && next === 'equinox' ? 50 : 0));
    html.dataset.wipe = toNight ? 'night' : 'day';
    document.startViewTransition(apply).finished.catch(() => {}).finally(() => {
      if (id !== wipeId) return;
      delete html.dataset.wipe;
      if (!toNight) return;
      html.classList.remove('afterglow');
      void html.offsetWidth;
      html.classList.add('afterglow');
      setTimeout(() => html.classList.remove('afterglow'), 2700);
    });
  }

  syncMode(html.dataset.mode || 'equinox');
  radios.forEach((r) => r.addEventListener('change', () => r.checked && setMode(r.value)));

  /* ── Drag-the-Terminator estimator visual sync ────────────────────── */
  const bal = document.getElementById('bal');
  const range = document.getElementById('offload-range');
  const balRest = document.getElementById('bal-rest');
  if (bal && range) {
    const syncBal = () => {
      const pct = Number(range.value) || 35;
      bal.style.setProperty('--pct', String(pct));
      if (balRest) balRest.textContent = `${100 - pct}%`;
    };
    syncBal();
    range.addEventListener('input', syncBal);
  }

  /* ── Hero & Closing "Install with one prompt" scroll + honest clipboard status (L12-02) ── */
  const copyStatus = document.getElementById('hero-copy-status');
  const onboardEl = document.getElementById('onboard');
  let statusTimer = 0;
  function setCopyStatus(msg) {
    if (!copyStatus) return;
    copyStatus.textContent = msg;
    clearTimeout(statusTimer);
    statusTimer = setTimeout(() => {
      copyStatus.textContent = '';
    }, 6500);
  }
  document.querySelectorAll('[data-copy-target="prompt-static"]').forEach((btn) => {
    btn.addEventListener('click', () => {
      if (onboardEl) {
        onboardEl.scrollIntoView({ behavior: RM.matches ? 'auto' : 'smooth', block: 'center' });
      }
      if (!copyStatus) return;
      // Wait for frozen app.js's async clipboard handler to resolve and update button text before confirming!
      let settled = false;
      const reportOutcome = () => {
        if (settled) return;
        const txt = (btn.textContent || '').trim();
        if (txt === 'Copied!') {
          settled = true;
          mo.disconnect();
          setCopyStatus('Prompt copied. Paste it into Claude Code, Codex, or Antigravity.');
        } else if (txt === 'Select & copy') {
          settled = true;
          mo.disconnect();
          setCopyStatus('Clipboard blocked — select and copy the prompt below.');
          const tabPrompt = document.getElementById('tab-prompt');
          if (tabPrompt && !tabPrompt.classList.contains('active')) {
            tabPrompt.click();
          }
          const cmdEl = document.getElementById('hero-cmd');
          if (cmdEl && window.getSelection) {
            const range = document.createRange();
            range.selectNodeContents(cmdEl);
            const sel = window.getSelection();
            if (sel) {
              sel.removeAllRanges();
              sel.addRange(range);
            }
          }
        }
      };
      const mo = new MutationObserver(reportOutcome);
      mo.observe(btn, { childList: true, characterData: true, subtree: true });
      setTimeout(() => {
        reportOutcome();
        if (!settled) {
          mo.disconnect();
        }
      }, 3500);
    });
  });

  /* ── Scroll reveals (M12-14: opt-in html.js-reveal so blocked JS never hides content) ── */
  const reveals = [...document.querySelectorAll('[data-reveal]')];
  if (reveals.length > 0) {
    if (RM.matches || !('IntersectionObserver' in window)) {
      reveals.forEach((el) => el.classList.add('in'));
    } else {
      reveals.forEach((el) => {
        const rect = el.getBoundingClientRect();
        if (rect.top < window.innerHeight * 0.96) el.classList.add('in');
      });
      html.classList.add('js-reveal');
      const io = new IntersectionObserver(
        (entries) => {
          entries.forEach((entry) => {
            if (!entry.isIntersecting) return;
            entry.target.classList.add('in');
            io.unobserve(entry.target);
          });
        },
        { threshold: 0.08 }
      );
      reveals.forEach((el) => {
        if (!el.classList.contains('in')) io.observe(el);
      });
    }
  }

  /* ── Equinox Transit EQ-7420 (scripted replay) ────────────────────── */
  const root = document.getElementById('transit');
  if (!root) return;

  const $ = (s, r = root) => r.querySelector(s);
  const $$ = (s, r = root) => [...r.querySelectorAll(s)];
  const keys = $$('.tx-key');
  const ros = $$('.tx-ro');
  const disc = $('.tx-disc');
  const pkt = $('.tx-pkt');
  const scr = { day: $('[data-screen="day"]'), night: $('[data-screen="night"]') };
  const hd = { day: $('[data-head="day"]'), night: $('[data-head="night"]') };
  const ch = Object.fromEntries($$('.tx-ch').map((n) => [n.dataset.ch, n]));
  const cap = document.getElementById('tx-caption');
  const playBtn = document.getElementById('tx-play');
  const panel = document.getElementById('tx-panel');

  const int = (n) => Math.round(n).toLocaleString('en-US');
  const LOCK =
    '<svg viewBox="0 0 12 13" aria-hidden="true"><path class="shk" d="M3.5 6V4a2.5 2.5 0 0 1 5 0v2"/><rect x="2" y="6" width="8" height="6" rx="1"/></svg>';
  const ICON = { pause: 'M1 0h3v10H1zM6 0h3v10H6z', play: 'M2 0l8 5-8 5z' };
  const SEQ = ['relay', 'guard', 'strip', 'offload'];
  const HOLD = 2400;

  let rot = 0;
  let cur = null;
  let clock = 0;
  let idx = 0;
  let playing = false;
  let auto = true;
  let last = 0;
  let raf = 0;
  let rolls = [];
  let onscreen = true;
  let userInteracted = false;

  function enableLiveCaption() {
    if (userInteracted || !cap) return;
    userInteracted = true;
    cap.setAttribute('aria-live', 'polite');
  }

  const A = {
    st(id, text, state = 'idle') {
      ch[id].dataset.state = state;
      $('[data-st]', ch[id]).textContent = text;
    },
    q(id, v, label) {
      ch[id].style.setProperty('--v', String(v));
      if (label != null) $('[data-q]', ch[id]).textContent = label;
    },
    head(d, n) {
      hd.day.textContent = d;
      hd.night.textContent = n;
    },
    set(side, markup, tail = false) {
      scr[side].innerHTML = markup;
      scr[side].classList.toggle('tail', tail);
    },
    add(side, markup, cls = '') {
      const d = document.createElement('div');
      d.className = 'ln ' + cls;
      d.innerHTML = markup;
      scr[side].append(d);
      return d;
    },
    cross(dir, color) {
      rot += dir === 'dn' ? 360 : -360;
      disc.style.setProperty('--rot', `${rot}deg`);
      pkt.style.setProperty('--pc', `var(--${color})`);
      pkt.classList.remove('dn', 'nd');
      void pkt.offsetWidth;
      pkt.classList.add(dir);
    },
    ro(i, label, markup, cls = '') {
      $('.tx-ro-l', ros[i]).textContent = label;
      const v = $('.tx-ro-v', ros[i]);
      v.innerHTML = markup;
      v.className = 'tx-ro-v ' + cls;
    },
    roll(i, from, to, dur, fmt = int) {
      rolls.push({ el: $('.tx-ro-v b', ros[i]), from, to, t0: clock, dur, fmt });
    },
    say(t) {
      if (cap) cap.textContent = t;
    },
  };

  const type = (side, t0, gap, lines) => lines.map(([markup, cls], i) => [t0 + gap * i, () => A.add(side, markup, cls)]);
  const row = (i) => $$('.lg', scr.night)[i];
  const lease = (i, who, color) => {
    const r = row(i);
    if (!r) return;
    r.classList.remove('deny');
    r.classList.add('locked');
    r.style.setProperty('--hc', `var(--${color})`);
    $('.lg-h', r).textContent = who;
    r.dataset.t0 = String(clock);
  };
  /* CSP-safe: data-c selects provider color in CSS; --v is set via CSSOM after insert */
  const gq = (name, color, v, reset) =>
    `<div class="gq" data-c="${color}"><span class="gq-n">${name}</span><span class="tx-meter"></span><span class="gq-p">${Math.round(v * 100)}%</span><span class="gq-r">${reset}</span></div>`;
  const setGq = (i, v) => {
    const g = $$('.gq', scr.day)[i];
    if (!g) return null;
    g.style.setProperty('--v', String(v));
    $('.gq-p', g).textContent = `${Math.round(v * 100)}%`;
    return g;
  };

  const SC = {
    relay: () => ({
      dur: 9400,
      setup() {
        A.head('Weekly quota radar', 'Handoff buffer');
        A.set(
          'day',
          gq('CLAUDE', 'clay', 0.91, 'resets in 3d 5h') +
            gq('CODEX', 'graphite', 0.38, 'resets in 1d 2h') +
            gq('GEMINI', 'cobalt', 0.64, 'resets in 5d 9h')
        );
        setGq(0, 0.91);
        setGq(1, 0.38);
        setGq(2, 0.64);
        A.set('night', '<div class="ln k">— no handoff in flight —</div>');
        A.q('claude', 0.91, '91%');
        A.ro(0, 'Capped', '<b>—</b>');
        A.ro(1, 'Relayed to', '<b>—</b>');
        A.ro(2, 'Capture', '<b>—</b>');
        A.ro(3, 'Carried', '<b>—</b>');
        A.say('Claude is mid-refactor at 91% of its weekly quota.');
      },
      steps: [
        [400, () => A.st('claude', 'refactor leases.rs', 'ok')],
        [900, () => { setGq(0, 1); A.q('claude', 1, '100%'); }],
        [2300, () => {
          const g = setGq(0, 1);
          if (g) g.classList.add('cap');
          A.st('claude', 'weekly cap · resets 3d 5h', 'cap');
          A.ro(0, 'Capped', '<b>CLAUDE</b>');
        }],
        [3000, () => {
          A.cross('dn', 'clay');
          A.set('night', '');
          A.st('brain', 'capturing handoff…', 'busy');
          A.ro(2, 'Capture', '<b>1</b><small>command</small>');
        }],
        ...type('night', 3350, 260, [
          ['<b>handoff</b> #4128 · from claude', 'hl'],
          ['branch   feat/wildcard-leases'],
          ['diff     +212 −48 · 6 files'],
          ['next     wire TTL sweep, add tests'],
        ]),
        [4650, () => {
          A.st('brain', 'handoff #4128 saved', 'ok');
          const g = $$('.gq', scr.day)[1];
          if (g) g.classList.add('pick');
        }],
        [5400, () => A.cross('nd', 'lume')],
        [5900, () => A.st('codex', 'loading handoff #4128', 'busy')],
        [7000, () => {
          A.st('codex', 'resumed feat/wildcard-leases', 'ok');
          A.ro(1, 'Relayed to', '<b>CODEX</b>');
          setGq(1, 0.41);
          A.q('codex', 0.41, '41%');
        }],
        [7900, () => {
          A.ro(3, 'Carried', '<b>branch</b><small>· diff · next</small>', 'is-lume');
          A.say('Claude hit its weekly cap mid-task. One handoff command saved branch, diff and next step for Codex.');
        }],
      ],
    }),

    guard: () => ({
      dur: 9600,
      setup() {
        A.head('Intents', 'Lease ledger');
        A.set('day', '');
        A.set(
          'night',
          ['src/hub/router.rs', 'src/hub/leases.rs', 'tests/router_test.rs', 'web/src/Flow.tsx']
            .map((p) => `<div class="lg">${LOCK}<span class="lg-p">${p}</span><span class="lg-h">—</span><span class="lg-t">—</span></div>`)
            .join('')
        );
        A.ro(0, 'Agents', '<b>3</b>');
        A.ro(1, 'Leases', '<b>0</b>');
        A.ro(2, 'Denied', '<b>0</b>');
        A.ro(3, 'Collisions', '<b>0</b>');
        A.say('Three agents, one repo. Watch what happens when two reach for the same file.');
      },
      steps: [
        [500, () => { A.st('claude', 'lease src/hub/router.rs', 'busy'); A.add('day', '<b>claude</b> → lease src/hub/router.rs'); }],
        [950, () => A.cross('dn', 'clay')],
        [1450, () => { lease(0, 'CLAUDE', 'clay'); A.st('claude', 'editing router.rs', 'ok'); A.ro(1, 'Leases', '<b>1</b>'); }],
        [2100, () => { A.st('gemini', 'lease web/src/Flow.tsx', 'busy'); A.add('day', '<b>gemini</b> → lease web/src/Flow.tsx'); }],
        [2500, () => A.cross('dn', 'cobalt')],
        [3000, () => { lease(3, 'GEMINI', 'cobalt'); A.st('gemini', 'editing Flow.tsx', 'ok'); A.ro(1, 'Leases', '<b>2</b>'); }],
        [3800, () => { A.st('codex', 'lease src/hub/router.rs', 'busy'); A.add('day', '<b>codex</b>  → lease src/hub/router.rs'); }],
        [4200, () => A.cross('dn', 'graphite')],
        [4700, () => { const r = row(0); if (r) r.classList.add('deny'); A.ro(2, 'Denied', '<b>1</b>'); }],
        [5000, () => A.cross('nd', 'fail')],
        [5500, () => { A.st('codex', 'denied · held by claude', 'deny'); A.add('day', '<b>codex</b>  ← DENIED · held by claude', 'err'); }],
        [6500, () => {
          const r = row(0);
          if (r) r.classList.remove('deny');
          A.st('codex', 're-plan → router_test.rs', 'busy');
          A.add('day', '<b>codex</b>  → lease tests/router_test.rs');
        }],
        [6900, () => A.cross('dn', 'graphite')],
        [7400, () => { lease(2, 'CODEX', 'graphite'); A.st('codex', 'editing router_test.rs', 'ok'); A.ro(1, 'Leases', '<b>3</b>'); }],
        [8200, () => { A.ro(3, 'Collisions', '<b>0</b>', 'is-lume'); A.say('Codex asked for a file Claude held. Equinox refused the advisory lease, Codex re-planned, and nobody lost work.'); }],
      ],
      frame() {
        $$('.lg[data-t0]', scr.night).forEach((r) => {
          const s = Math.max(0, 900 - ((clock - Number(r.dataset.t0)) / 1000) * 2.6) | 0;
          $('.lg-t', r).textContent = `${(s / 60) | 0}:${String(s % 60).padStart(2, '0')}`;
        });
      },
    }),

    strip: () => {
      /* Fixture from src/filter.rs: 65 lines of vitest output reduced to 6 signal lines */
      const RAW = [
        ' ✓ src/test_0.spec.ts (4 tests) 12ms',
        ' ✓ src/test_1.spec.ts (4 tests) 12ms',
        ' ✓ src/test_2.spec.ts (4 tests) 11ms',
        ' ✓ src/test_3.spec.ts (4 tests) 13ms',
        ' ✓ src/test_4.spec.ts (4 tests) 10ms',
        ' ✓ … 55 more passing test suites …',
        '! FAIL  src/billing.spec.ts > calculates tax',
        '!AssertionError: expected 10 to equal 12',
        '!    at src/billing.spec.ts:19:5',
        '    at node_modules/vitest/dist/runner.js:99:1',
        '    at node_modules/vitest/dist/chunk.js:42:9',
        '!--- Summary ---',
        '!Test Files  1 failed | 60 passed (61)',
        '!raw log -> ~/.equinox/filter_logs/cmd_3f9a.log',
      ];
      return {
        dur: 9400,
        setup() {
          A.head('What the model reads', 'vitest · src/filter.rs fixture');
          A.set('day', '<div class="ln k">— waiting for filtered output —</div>');
          A.set('night', '<div class="ln sig">$ npx vitest run</div><i class="tx-blade"></i>', true);
          A.st('local', 'idle · filter needs no GPU');
          A.ro(0, 'Raw in', '<b>0</b><small>lines</small>');
          A.ro(1, 'Sent out', '<b>—</b>');
          A.ro(2, 'Noise cut', '<b>—</b>');
          A.ro(3, 'GPU used', '<b>0</b><small>deterministic</small>');
          A.say('Our src/filter.rs fixture: 65 lines of vitest output in, 6 lines out. The failure survives.');
        },
        steps: [
          [400, () => A.roll(0, 0, 65, 2000)],
          ...RAW.map((l, i) => [
            450 + i * 145,
            () => {
              const sig = l[0] === '!';
              const d = A.add('night', (sig ? l.slice(1) : l).replace(/</g, '&lt;'), sig ? 'raw is-sig' : 'raw');
              d.style.setProperty('--w', `${Math.min(96, l.length * 2.1)}%`);
            },
          ]),
          [2900, () => {
            const blade = $('.tx-blade', scr.night);
            if (blade) blade.classList.add('run');
            A.st('brain', 'equinox filter · vitest', 'busy');
          }],
          [3200, () => $$('.raw', scr.night).forEach((n) => n.classList.add(n.classList.contains('is-sig') ? 'sig' : 'noise'))],
          [4000, () => { A.cross('nd', 'lume'); A.set('day', ''); A.st('brain', 'kept 6 of 65 lines', 'ok'); }],
          ...type('day', 4350, 200, [
            ['<b>FAIL</b>  src/billing.spec.ts &gt; calculates tax', 'err'],
            ['AssertionError: expected 10 to equal 12', 'hl'],
            ['    at src/billing.spec.ts:19:5'],
            ['--- Summary ---', 'k'],
            ['Test Files  1 failed | 60 passed (61)', 'hl'],
            ['full raw log saved to ~/.equinox/filter_logs/', 'k'],
          ]),
          [5700, () => {
            A.ro(1, 'Sent out', '<b>0</b><small>lines</small>');
            A.roll(1, 0, 6, 550);
            A.st('claude', 'reads 6 lines, not 65', 'ok');
          }],
          [6500, () => {
            A.ro(2, 'Noise cut', '<b>−0%</b><small>this run</small>', 'is-lume');
            A.roll(2, 0, 90, 750, (n) => `−${Math.round(n)}%`);
          }],
          [7500, () => {
            A.say('Deterministic filtering kept the failing assertion and stack frame while saving the raw log on disk — 0 GPU required.');
          }],
        ],
      };
    },

    offload: () => ({
      dur: 9800,
      setup() {
        A.head('Work order', 'qwen3.5:9b · separate worktree');
        A.set('day', '');
        A.set('night', '<div class="ln k">— GPU idle · waiting for L1 slice —</div>');
        A.ro(0, 'Scope', '<b>—</b>');
        A.ro(1, 'Route', '<b>—</b>');
        A.ro(2, 'Avg run', '<b>—</b>');
        A.ro(3, 'API fees', '<b>—</b>');
        A.say('Claude needs a small unit-test slice. Small, checkable edits go to your local GPU.');
      },
      steps: [
        [400, () => { A.st('claude', 'writing work order', 'busy'); A.add('day', '<b>wo_7f3a91</b> · add unit tests', 'hl'); }],
        [750, () => A.add('day', 'target  tests/leases_test.rs')],
        [1100, () => { A.add('day', 'scope   1 file · ≤450 lines · L1'); A.ro(0, 'Scope', '<b>1 file</b><small>L1</small>'); }],
        [1450, () => A.add('day', '<div class="tier"><span>L0</span><span>L1</span><span>L2</span><em>│</em><span>L3</span><span>L4</span></div>', 'tierln')],
        [2100, () => {
          const t = $$('.tier span', scr.day)[1];
          if (t) t.classList.add('on');
          A.ro(1, 'Route', '<b>L1 → LOCAL</b>');
          A.st('claude', 'L1 slice → local GPU', 'ok');
        }],
        [2700, () => A.cross('dn', 'clay')],
        [3200, () => {
          A.set('night', '');
          A.st('local', 'qwen3.5:9b · editing', 'busy');
          A.ro(2, 'Avg run', '<b>~2 min</b><small>ledger</small>');
        }],
        ...type('night', 3350, 300, [
          ['+ #[test]', 'add'],
          ['+ fn ttl_expires_after_deadline() {', 'add'],
          ['+     let l = Lease::new("a.rs", 900);', 'add'],
          ['+     assert!(l.expired_at(901));', 'add'],
          ['+ }', 'add'],
        ]),
        [5300, () => A.add('night', 'verify  cargo test leases:: <b>passed ✓</b>')],
        [6100, () => A.cross('nd', 'lume')],
        [6600, () => {
          A.st('local', 'verified · diff hash matched', 'ok');
          A.add('day', '<b>✓ ready</b> +5 −0 · check passed', 'add');
          A.st('claude', 'reviewing 5-line diff', 'ok');
        }],
        [7500, () => {
          A.ro(3, 'API fees', '<b>$0.00</b>', 'is-lume');
          A.say('Small L1 slices go to qwen3.5:9b at $0 API fees (about 2 min avg). Multi-file work stays on the frontier (0 of 6 locally).');
        }],
      ],
    }),
  };

  function reset() {
    A.st('claude', 'idle');
    A.st('codex', 'idle');
    A.st('gemini', 'idle');
    A.st('local', 'idle · qwen3.5:9b');
    A.st('brain', 'sqlite + fts5');
    A.q('claude', 0.74, '74%');
    A.q('codex', 0.38, '38%');
    A.q('gemini', 0.64, '64%');
    A.q('local', 0.52, 'GPU');
  }

  function load(id) {
    cancelAnimationFrame(raf);
    cur = SC[id]();
    cur.id = id;
    cur.steps.sort((a, b) => a[0] - b[0]);
    clock = 0;
    idx = 0;
    rolls = [];
    root.dataset.sc = id;
    root.style.setProperty('--p', '0');
    keys.forEach((k) => {
      const on = k.dataset.sc === id;
      k.setAttribute('aria-selected', String(on));
      k.tabIndex = on ? 0 : -1;
      if (on && panel) panel.setAttribute('aria-labelledby', k.id);
    });
    reset();
    cur.setup();
    if (RM.matches) return finish();
    setPlaying(true);
  }

  function finish() {
    clock = cur.dur;
    while (idx < cur.steps.length) cur.steps[idx++][1]();
    rolls.forEach((r) => {
      if (r.el) r.el.textContent = r.fmt(r.to);
    });
    rolls = [];
    cur.frame?.();
    root.style.setProperty('--p', '1');
    setPlaying(false);
  }

  function setPlaying(on) {
    playing = on;
    const p = playBtn?.querySelector('path');
    if (p) p.setAttribute('d', on ? ICON.pause : ICON.play);
    playBtn?.setAttribute('aria-label', on ? 'Pause replay' : 'Play replay');
    cancelAnimationFrame(raf);
    if (on && onscreen && !document.hidden) {
      last = performance.now();
      raf = requestAnimationFrame(frame);
    }
  }

  function frame(now) {
    clock += Math.min(64, now - last);
    last = now;
    while (idx < cur.steps.length && cur.steps[idx][0] <= clock) cur.steps[idx++][1]();
    rolls = rolls.filter((r) => {
      const k = Math.min(1, (clock - r.t0) / r.dur);
      if (r.el) r.el.textContent = r.fmt(r.from + (r.to - r.from) * (1 - (1 - k) ** 3));
      return k < 1;
    });
    cur.frame?.();
    root.style.setProperty('--p', Math.min(1, clock / cur.dur).toFixed(4));
    if (clock >= cur.dur + (auto ? HOLD : 0)) {
      return auto ? load(SEQ[(SEQ.indexOf(cur.id) + 1) % SEQ.length]) : setPlaying(false);
    }
    raf = requestAnimationFrame(frame);
  }

  keys.forEach((k, i) => {
    k.addEventListener('click', () => {
      enableLiveCaption();
      auto = false;
      load(k.dataset.sc);
    });
    k.addEventListener('keydown', (e) => {
      const d = { ArrowRight: 1, ArrowDown: 1, ArrowLeft: -1, ArrowUp: -1 }[e.key];
      const j = e.key === 'Home' ? 0 : e.key === 'End' ? keys.length - 1 : d ? (i + d + keys.length) % keys.length : -1;
      if (j < 0) return;
      e.preventDefault();
      enableLiveCaption();
      auto = false;
      keys[j].focus();
      load(keys[j].dataset.sc);
    });
  });

  playBtn?.addEventListener('click', () => {
    enableLiveCaption();
    auto = false;
    if (playing) return setPlaying(false);
    if (clock >= cur.dur) load(cur.id);
    else setPlaying(true);
  });

  if ('IntersectionObserver' in window) {
    new IntersectionObserver(
      ([e]) => {
        onscreen = e.isIntersecting;
        setPlaying(playing);
      },
      { threshold: 0.2 }
    ).observe(root);
  }
  document.addEventListener('visibilitychange', () => setPlaying(playing));

  load('relay');
})();
