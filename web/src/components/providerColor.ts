export function providerColor(provider: string, kind?: string): string {
  const p = provider.toLowerCase();
  if (kind === 'local' || p === 'local') return '#1e8e3e';
  if (p.includes('claude')) return '#c25e2c';
  if (p.includes('codex')) return '#1d1d1f';
  if (p.includes('gemini') || p.includes('anti')) return '#0071e3';
  return '#6e6e73';
}