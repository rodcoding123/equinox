import crypto from 'node:crypto';

export const LICENSE_PREFIX = 'EQX1';
export const DEFAULT_OFFICIAL_PUBLIC_KEY_B64URL = 'i4ow4R3Q188rskUhCG8jp5FYMmrABRgbgFvXHySWJvQ';

export function loadSigningKeys(env = process.env) {
  const privB64 = (env.LICENSE_PRIVATE_KEY_B64 || '').trim();
  const pubB64Url = (env.LICENSE_PUBLIC_KEY_B64URL || DEFAULT_OFFICIAL_PUBLIC_KEY_B64URL).trim();

  let privateKey = null;
  if (privB64) {
    const pem = Buffer.from(privB64, 'base64').toString('utf8');
    privateKey = crypto.createPrivateKey(pem);
  }

  let publicKey = null;
  let sha256Prefix = '';
  if (pubB64Url) {
    const rawPub = Buffer.from(pubB64Url, 'base64url');
    if (rawPub.length !== 32) {
      throw new Error('LICENSE_PUBLIC_KEY_B64URL must decode to 32 raw Ed25519 bytes');
    }
    sha256Prefix = crypto.createHash('sha256').update(rawPub).digest('hex').slice(0, 16);
    const spkiHeader = Buffer.from('302a300506032b6570032100', 'hex');
    publicKey = crypto.createPublicKey({
      key: Buffer.concat([spkiHeader, rawPub]),
      format: 'der',
      type: 'spki',
    });
  }

  // Mandatory self-test: if a private key is configured, it MUST match the configured public verifying key!
  if (privateKey) {
    if (!publicKey) {
      throw new Error('LICENSE_PRIVATE_KEY_B64 is set without a matching LICENSE_PUBLIC_KEY_B64URL');
    }
    const probe = Buffer.from('EQX1.self-test-probe', 'utf8');
    const sig = crypto.sign(null, probe, privateKey);
    const ok = crypto.verify(null, probe, publicKey, sig);
    if (!ok) {
      throw new Error('Ed25519 keypair mismatch: LICENSE_PRIVATE_KEY_B64 does not match LICENSE_PUBLIC_KEY_B64URL');
    }
  }

  return { privateKey, publicKey, pubB64Url, sha256Prefix };
}

/**
 * Signs an Equinox v1 offline license payload using Ed25519.
 * Exact wire format verified by Rust `src/license.rs`:
 *   EQX1.<base64url(utf8_json)>.<base64url(ed25519_sig_over("EQX1." + payload_b64url))>
 */
export function signLicensePayload(payload, privateKey) {
  if (!privateKey) {
    throw new Error('LICENSE_PRIVATE_KEY_B64 is not configured');
  }
  const normalized = {
    v: 1,
    id: String(payload.id || '').trim(),
    tier: payload.tier === 'company' ? 'company' : 'individual',
    seats: payload.tier === 'company' ? Math.max(1, Math.min(10000, Math.trunc(Number(payload.seats) || 1))) : 1,
    email: String(payload.email || '').trim().slice(0, 320),
    issued_at: Math.trunc(Number(payload.issued_at)),
    updates_until: Math.trunc(Number(payload.updates_until)),
    mode: payload.mode === 'live' ? 'live' : 'test',
  };

  if (!normalized.id || !normalized.email.includes('@')) {
    throw new Error('Invalid license payload id or email');
  }
  if (!Number.isFinite(normalized.issued_at) || !Number.isFinite(normalized.updates_until) || normalized.updates_until <= normalized.issued_at) {
    throw new Error('Invalid license payload timestamps');
  }

  const payloadB64 = Buffer.from(JSON.stringify(normalized), 'utf8').toString('base64url');
  const signingInput = Buffer.from(`${LICENSE_PREFIX}.${payloadB64}`, 'utf8');
  const signature = crypto.sign(null, signingInput, privateKey);
  const sigB64 = signature.toString('base64url');
  return {
    payload: normalized,
    licenseKey: `${LICENSE_PREFIX}.${payloadB64}.${sigB64}`,
  };
}

export function verifyLicenseKeyNode(rawKey, publicKey) {
  if (!publicKey) throw new Error('Public verifying key not loaded');
  const parts = String(rawKey || '').trim().split('.');
  if (parts.length !== 3 || parts[0] !== LICENSE_PREFIX) {
    throw new Error('Malformed EQX1 license key');
  }
  const signingInput = Buffer.from(`${parts[0]}.${parts[1]}`, 'utf8');
  const sig = Buffer.from(parts[2], 'base64url');
  if (sig.length !== 64) throw new Error('Invalid Ed25519 signature length');
  const ok = crypto.verify(null, signingInput, publicKey, sig);
  if (!ok) throw new Error('Ed25519 signature verification failed');
  return JSON.parse(Buffer.from(parts[1], 'base64url').toString('utf8'));
}
