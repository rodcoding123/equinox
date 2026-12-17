(() => {
  function fmtDate(unixSec) {
    try {
      return new Date(Number(unixSec) * 1000).toISOString().slice(0, 10);
    } catch {
      return String(unixSec);
    }
  }

  async function fetchSessionWithTimeout(sessionId, timeoutMs = 15000) {
    const controller = new AbortController();
    const timer = setTimeout(() => controller.abort(), timeoutMs);
    try {
      const resp = await fetch(`/api/checkout/session?session_id=${encodeURIComponent(sessionId)}`, {
        signal: controller.signal,
      });
      const data = await resp.json();
      return { resp, data };
    } finally {
      clearTimeout(timer);
    }
  }

  async function init(attempt = 1) {
    const params = new URLSearchParams(window.location.search);
    const sessionId = (params.get('session_id') || '').trim();
    const titleEl = document.getElementById('success-title');
    const subEl = document.getElementById('success-subtitle');
    const badgeEl = document.getElementById('success-badge');
    const resultEl = document.getElementById('license-result');
    const errEl = document.getElementById('license-error');

    if (!sessionId) {
      badgeEl.textContent = 'CHECKOUT RECEIPT UNAVAILABLE';
      titleEl.textContent = 'Missing Stripe Checkout Session';
      subEl.textContent = 'Return to the pricing page to start a license checkout.';
      errEl.textContent = 'No session_id query parameter was provided.';
      errEl.classList.remove('hidden');
      return;
    }

    try {
      const { resp, data } = await fetchSessionWithTimeout(sessionId);
      if (!resp.ok || !data.ok) {
        throw new Error(data.error || `Could not verify Stripe session (${resp.status})`);
      }

      if (!data.paid || !data.license) {
        badgeEl.textContent = 'PAYMENT PROCESSING';
        titleEl.textContent = 'Waiting for Stripe payment confirmation…';
        subEl.textContent = `Current Stripe status: ${data.payment_status || 'unpaid'}. Checking again automatically (${attempt}/4)…`;
        if (attempt < 4) {
          setTimeout(() => init(attempt + 1), 3000);
        }
        return;
      }

      // Redact session_id from browser history bar once redeemed!
      if (window.history && typeof window.history.replaceState === 'function') {
        window.history.replaceState(null, '', '/success');
      }

      const lic = data.license;
      badgeEl.textContent =
        lic.mode === 'test'
          ? 'STRIPE SANDBOX · VERIFIED ED25519 TEST KEY'
          : 'PAYMENT CONFIRMED · OFFLINE ED25519 KEY ISSUED';
      titleEl.textContent = 'Your Equinox offline license is ready.';
      subEl.textContent =
        'Save equinox.key locally right now. Equinox verifies this key 100% offline with zero phone-home and perpetual fallback.';

      if (lic.mode === 'test') {
        document.getElementById('success-sandbox-note')?.classList.remove('hidden');
      }

      document.getElementById('rec-id').textContent = lic.id;
      document.getElementById('rec-tier').textContent =
        lic.tier === 'company' ? `Company (${lic.seats} seat(s))` : 'Individual Pro (1 seat)';
      document.getElementById('rec-email').textContent = lic.email;
      document.getElementById('rec-until').textContent = fmtDate(lic.updates_until);
      document.getElementById('license-key-box').textContent = lic.license_key;

      resultEl.classList.remove('hidden');

      document.getElementById('copy-key-btn')?.addEventListener('click', async (ev) => {
        try {
          await navigator.clipboard.writeText(lic.license_key);
          ev.target.textContent = 'Copied!';
        } catch {
          ev.target.textContent = 'Select & copy';
        }
        setTimeout(() => {
          ev.target.textContent = 'Copy Key';
        }, 1500);
      });

      document.getElementById('copy-activate-btn')?.addEventListener('click', async (ev) => {
        try {
          const cmd = document.getElementById('activate-cmd').textContent.trim();
          await navigator.clipboard.writeText(cmd);
          ev.target.textContent = 'Copied!';
        } catch {
          ev.target.textContent = 'Select & copy';
        }
        setTimeout(() => {
          ev.target.textContent = 'Copy';
        }, 1500);
      });

      document.getElementById('download-key-btn')?.addEventListener('click', () => {
        const blob = new Blob([`${lic.license_key}\n`], { type: 'text/plain;charset=utf-8' });
        const url = URL.createObjectURL(blob);
        const a = document.createElement('a');
        a.href = url;
        a.download = 'equinox.key';
        document.body.appendChild(a);
        a.click();
        a.remove();
        URL.revokeObjectURL(url);
      });
    } catch (err) {
      badgeEl.textContent = 'VERIFICATION FAILED';
      titleEl.textContent = 'Could not issue license key';
      subEl.textContent = 'Please retry from the original checkout browser or contact licensing@outfight.studio.';
      errEl.textContent = err.name === 'AbortError' ? 'Request timed out while contacting Stripe. Refresh to retry.' : err.message;
      errEl.classList.remove('hidden');
    }
  }

  document.addEventListener('DOMContentLoaded', () => init(1));
})();
