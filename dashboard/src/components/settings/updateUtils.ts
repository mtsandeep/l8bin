const ANSI_CSI_RE = new RegExp(`${String.fromCharCode(27)}\\[[0-9;]*[A-Za-z]`, 'g');

export function cleanLogLine(line: string): string {
  return line.replace(ANSI_CSI_RE, '');
}

export function estimateUpdateProgress(lines: string[]): number {
  const joined = lines.join('\n').toLowerCase();
  let pct = 12;
  if (joined.includes('updating litebin') || joined.includes('downloading')) pct = 28;
  if (joined.includes('dashboard') || joined.includes('extracting')) pct = 52;
  if (joined.includes('writing') || joined.includes('dockerfile')) pct = 72;
  if (joined.includes('staging') || joined.includes('restart') || joined.includes('update_pending')) pct = 92;
  return Math.min(95, Math.max(pct, Math.min(88, 12 + lines.length * 4)));
}
